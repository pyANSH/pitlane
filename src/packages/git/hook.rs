//! The pre-commit hook Forge installs in every project's repo (config `secret_hook`, on by default): it runs
//! `forge git-hook pre-commit`, which scans what is staged with `secrets::scan_staged` and blocks the commit when
//! something looks like a secret or a dotenv file. Forge never replaces a hook it didn't write, and a repo that uses
//! `core.hooksPath` (husky, lefthook) is left alone: both show on the Git page.
//!
//! The hook passes when Forge is gone or can't answer: only exit code 3 from Forge blocks.

use crate::ext::git as xg;
use std::path::{Path, PathBuf};

pub const MARK: &str = "# forge-secret-hook";
/// What `forge git-hook pre-commit` exits with when it blocks.
pub const BLOCK: i32 = 3;

/// The hook script, pointing at this Forge binary (and `forge` on PATH when that one moved).
pub fn script(forge: &str) -> String {
    let q = forge.replace('\'', "'\\''");
    format!(
        "#!/bin/sh\n{MARK} v1: installed by Forge. It blocks commits of secrets and dotenv files.\n# Turn it off in Forge (Git page, or `secret_hook: false` in the git package config); skip once with --no-verify.\nFORGE='{q}'\n[ -x \"$FORGE\" ] || FORGE=$(command -v forge 2>/dev/null)\n[ -n \"$FORGE\" ] || exit 0\n\"$FORGE\" git-hook pre-commit\n[ $? -eq {BLOCK} ] && exit 1\nexit 0\n"
    )
}

/// The hooks folder git uses in this repo (worktrees share the main one), or why not.
fn hooks_dir(repo: &Path) -> Result<PathBuf, &'static str> {
    // Not through `xg::git`: its own `-c core.hooksPath=/dev/null` would answer. Reading config runs nothing.
    let probe = xg::sv(&["-C", &repo.to_string_lossy(), "config", "--get", "core.hooksPath"]);
    if xg::run("git", &probe, None, &[], 10).is_ok_and(|o| o.ok() && !o.out.trim().is_empty()) {
        return Err("hooks-path");
    }
    let o = xg::git(repo, &["rev-parse", "--git-common-dir"], 10).map_err(|_| "not-a-repo")?;
    if !o.ok() {
        return Err("not-a-repo");
    }
    let d = PathBuf::from(o.out.trim());
    Ok(if d.is_absolute() { d } else { repo.join(d) }.join("hooks"))
}

/// installed | foreign (another pre-commit hook) | hooks-path (core.hooksPath) | none | not-a-repo
pub fn state(repo: &Path) -> &'static str {
    match hooks_dir(repo) {
        Err(x) => x,
        Ok(d) => match std::fs::read_to_string(d.join("pre-commit")) {
            Ok(t) if t.contains(MARK) => "installed",
            Ok(_) => "foreign",
            Err(_) => "none",
        },
    }
}

/// Writes (or refreshes) Forge's hook. Never touches a hook Forge didn't write.
pub fn install(repo: &Path, forge: &str) -> Result<&'static str, String> {
    let d = hooks_dir(repo).map_err(|x| x.to_string())?;
    let f = d.join("pre-commit");
    let want = script(forge);
    match std::fs::read_to_string(&f) {
        Ok(t) if t == want => return Ok("installed"),
        Ok(t) if !t.contains(MARK) => return Ok("foreign"),
        _ => {}
    }
    std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    std::fs::write(&f, want).map_err(|e| format!("{}: {e}", f.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755));
    }
    Ok("installed")
}

/// Removes Forge's hook (only Forge's).
pub fn remove(repo: &Path) -> Result<bool, String> {
    let Ok(d) = hooks_dir(repo) else { return Ok(false) };
    let f = d.join("pre-commit");
    match std::fs::read_to_string(&f) {
        Ok(t) if t.contains(MARK) => std::fs::remove_file(&f).map(|_| true).map_err(|e| e.to_string()),
        _ => Ok(false),
    }
}

/// This Forge's binary, for the hook.
pub fn forge_exe() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "forge".into())
}

/// The git package's config front matter read from Forge's data folder, for the hook when no engine runs (Null when
/// there is no file or it doesn't read: the scan then runs with the defaults). Status `not-set-up` means the package
/// was uninstalled: the hook lets the commit through.
pub fn offline_config(data: &Path) -> serde_json::Value {
    let path = data.join("packages").join("git.md");
    std::fs::read_to_string(path).ok().and_then(|t| crate::packages::frontmatter::parse_doc(&t).ok()).map(|d| serde_json::Value::Object(d.front)).unwrap_or(serde_json::Value::Null)
}

/// What is staged in `repo`, scanned. `allow`: path globs the person allowed.
pub fn check_staged(repo: &Path, allow: &[String]) -> Result<Vec<super::secrets::Finding>, String> {
    let names = xg::git(repo, &["diff", "--cached", "--name-only", "-z", "--diff-filter=ACMR"], 30)?;
    if !names.ok() {
        return Err(names.why());
    }
    let names: Vec<String> = names.out.split('\0').filter(|s| !s.is_empty()).map(String::from).collect();
    if names.is_empty() {
        return Ok(vec![]);
    }
    let diff = xg::git(repo, &["diff", "--cached", "-U0", "--no-color", "--no-ext-diff", "--diff-filter=ACMR"], 60)?;
    Ok(super::secrets::scan_staged(&names, &diff.out, allow))
}

/// `forge git-hook pre-commit` in the repo git runs it in. Exit 0 passes, `BLOCK` blocks.
pub fn run_pre_commit(allow: &[String]) -> i32 {
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match check_staged(&here, allow) {
        Ok(f) if f.is_empty() => 0,
        Ok(f) => {
            eprintln!("Forge stopped this commit: {} thing{} look{} like a secret.", f.len(), if f.len() == 1 { "" } else { "s" }, if f.len() == 1 { "s" } else { "" });
            for x in f.iter().take(20) {
                if x.line == 0 {
                    eprintln!("  {}  ({})", x.path, x.rule);
                } else {
                    eprintln!("  {}:{}  {}  ({})", x.path, x.line, x.preview.trim(), x.rule);
                }
            }
            eprintln!("Keep keys in Forge's vault (forge env / set_env_from_user) and dotenv files out of git (add them to .gitignore).");
            eprintln!("A false alarm? Add `forge:allow-secret` to that line, or commit once with --no-verify.");
            BLOCK
        }
        // Forge can't tell: never block on its own failure.
        Err(x) => {
            eprintln!("forge: secret check skipped: {x}");
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_scan_and_remove() {
        let tmp = std::env::temp_dir().join(format!("forge-githook-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&tmp).unwrap();
        let g = |a: &[&str]| assert!(xg::git(&tmp, a, 30).unwrap().ok(), "{a:?}");
        g(&["init", "-q"]);
        assert_eq!(state(&tmp), "none");
        assert_eq!(install(&tmp, "/opt/forge/forge").unwrap(), "installed");
        assert_eq!(state(&tmp), "installed");
        let text = std::fs::read_to_string(tmp.join(".git/hooks/pre-commit")).unwrap();
        assert!(text.contains("FORGE='/opt/forge/forge'") && text.contains("git-hook pre-commit"), "{text}");
        // Staged secrets and dotenv files are found; a clean file passes.
        std::fs::write(tmp.join(".env"), "A=1\n").unwrap();
        std::fs::write(tmp.join("app.js"), "const k = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789\";\nconsole.log(1);\n").unwrap();
        std::fs::write(tmp.join("ok.txt"), "hello\n").unwrap();
        g(&["add", "-f", ".env", "app.js", "ok.txt"]);
        let f = check_staged(&tmp, &[]).unwrap();
        assert_eq!(f.iter().map(|x| (x.path.as_str(), x.line)).collect::<Vec<_>>(), vec![(".env", 0), ("app.js", 1)]);
        assert!(check_staged(&tmp, &[".env".into(), "app.js".into()]).unwrap().is_empty());
        // Someone else's hook is never replaced or removed.
        std::fs::write(tmp.join(".git/hooks/pre-commit"), "#!/bin/sh\nnpx lint-staged\n").unwrap();
        assert_eq!(install(&tmp, "/x").unwrap(), "foreign");
        assert!(!remove(&tmp).unwrap());
        std::fs::remove_file(tmp.join(".git/hooks/pre-commit")).unwrap();
        install(&tmp, "/x").unwrap();
        assert!(remove(&tmp).unwrap());
        assert_eq!(state(&tmp), "none");
        g(&["config", "core.hooksPath", ".husky"]);
        assert_eq!(state(&tmp), "hooks-path");
        assert!(install(&tmp, "/x").is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }
}
