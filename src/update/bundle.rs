//! Replacing a whole `Forge.app`. The new bundle is unpacked beside the old one (same volume, so every step is a
//! rename), checked, then: old `Forge.app` -> `Forge.previous.app`, new -> `Forge.app`. Going back is the same two
//! renames the other way. Only unpacking (`ditto`) and clearing quarantine (`xattr`) are macOS programs; the rest is
//! plain file renames, tested on Linux on a fake bundle.

use std::path::{Path, PathBuf};

/// The program inside a bundle.
pub fn binary(bundle: &Path) -> PathBuf {
    bundle.join("Contents/MacOS/forge")
}

/// `Forge.app` -> `Forge.previous.app`, beside it.
pub fn previous_of(bundle: &Path) -> PathBuf {
    sibling(bundle, "previous")
}

fn sibling(bundle: &Path, tag: &str) -> PathBuf {
    let stem = bundle.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Forge".into());
    bundle.with_file_name(format!("{stem}.{tag}.app"))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
/// The version an `Info.plist` (XML, as `scripts/package-macos.sh` writes it) declares.
pub fn plist_version(xml: &str) -> Option<String> {
    let after = &xml[xml.find("<key>CFBundleShortVersionString</key>")? + "<key>CFBundleShortVersionString</key>".len()..];
    let after = after.trim_start();
    let rest = after.strip_prefix("<string>")?;
    let v = &rest[..rest.find("</string>")?];
    Some(v.trim().to_string())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
/// The one `.app` folder `ditto` unpacked into `dir`, checked: it has its program and says it is `version`.
pub fn check_unpacked(dir: &Path, version: &str) -> Result<PathBuf, String> {
    let apps: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|x| x.to_string())?
        .flatten()
        .map(|x| x.path())
        .filter(|p| p.is_dir() && p.extension().is_some_and(|x| x == "app"))
        .collect();
    let [app] = apps.as_slice() else { return Err("the downloaded app isn't a single Forge.app".into()) };
    if !binary(app).is_file() {
        return Err("the downloaded Forge.app has no program inside".into());
    }
    let plist = std::fs::read_to_string(app.join("Contents/Info.plist")).map_err(|_| "the downloaded Forge.app has no Info.plist".to_string())?;
    match plist_version(&plist) {
        Some(v) if v == version => Ok(app.clone()),
        Some(v) => Err(format!("the downloaded Forge.app is version {v}, not {version}")),
        None => Err("the downloaded Forge.app doesn't say its version".into()),
    }
}

/// Puts `new` where `bundle` is and keeps the old one as `Forge.previous.app`. Returns where the old one is. If the
/// second rename fails the old bundle goes back, so `bundle` always holds a whole app.
pub fn swap(new: &Path, bundle: &Path) -> Result<PathBuf, String> {
    let previous = previous_of(bundle);
    if previous.exists() {
        std::fs::remove_dir_all(&previous).map_err(|x| format!("can't remove the older copy {} ({x})", previous.display()))?;
    }
    std::fs::rename(bundle, &previous).map_err(|x| format!("can't move {} aside ({x})", bundle.display()))?;
    if let Err(x) = std::fs::rename(new, bundle) {
        let _ = std::fs::rename(&previous, bundle);
        return Err(format!("can't put the new Forge.app in place ({x})"));
    }
    Ok(previous)
}

/// Back to the kept bundle: the failed one is moved aside and deleted. Run after its engines were stopped.
pub fn restore(bundle: &Path, previous: &Path) -> Result<(), String> {
    if !previous.is_dir() {
        return Err(format!("{} isn't there", previous.display()));
    }
    let failed = sibling(bundle, "failed");
    if failed.exists() {
        let _ = std::fs::remove_dir_all(&failed);
    }
    let moved = bundle.exists();
    if moved {
        std::fs::rename(bundle, &failed).map_err(|x| x.to_string())?;
    }
    if let Err(x) = std::fs::rename(previous, bundle) {
        if moved {
            let _ = std::fs::rename(&failed, bundle);
        }
        return Err(x.to_string());
    }
    let _ = std::fs::remove_dir_all(&failed);
    Ok(())
}

/// Unpacks the verified zip into a fresh folder beside `bundle` (same volume) and checks what came out. Returns the
/// folder (delete it when done) and the new bundle in it.
#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
pub fn unpack(zip: &Path, bundle: &Path, version: &str) -> Result<(PathBuf, PathBuf), String> {
    let parent = bundle.parent().ok_or("no folder")?;
    let tmp = parent.join(format!(".forge-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir(&tmp).map_err(|x| format!("can't write to {} ({x})", parent.display()))?;
    let out = std::process::Command::new("/usr/bin/ditto").arg("-x").arg("-k").arg(zip).arg(&tmp).output();
    let ok = matches!(&out, Ok(o) if o.status.success());
    let checked = if ok { check_unpacked(&tmp, version) } else { Err("the new Forge.app couldn't be unpacked".into()) };
    match checked {
        Ok(app) => Ok((tmp, app)),
        Err(m) => {
            let _ = std::fs::remove_dir_all(&tmp);
            Err(m)
        }
    }
}

#[cfg(not(target_os = "macos"))]
#[cfg_attr(test, allow(dead_code))]
pub fn unpack(_: &Path, _: &Path, _: &str) -> Result<(PathBuf, PathBuf), String> {
    Err("not on this system".into())
}

/// A bundle that came over the network may carry the quarantine flag, which would stop it with a dialog nobody is
/// there to answer. Nothing to do when it isn't set.
#[cfg_attr(test, allow(dead_code))]
pub fn unquarantine(bundle: &Path) {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        let _ = Command::new("/usr/bin/xattr").arg("-dr").arg("com.apple.quarantine").arg(bundle).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = bundle;
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>forge</string>
  <key>CFBundleShortVersionString</key><string>3.3.0</string>
  <key>CFBundleVersion</key><string>3.3.0</string>
</dict>
</plist>"#;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-bundle-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn app(at: &Path, version: &str, body: &str) {
        std::fs::create_dir_all(at.join("Contents/MacOS")).unwrap();
        std::fs::write(binary(at), body).unwrap();
        std::fs::write(at.join("Contents/Info.plist"), PLIST.replace("3.3.0", version)).unwrap();
    }

    #[test]
    fn the_plist_version_is_read() {
        assert_eq!(plist_version(PLIST).as_deref(), Some("3.3.0"));
        assert_eq!(plist_version("<key>CFBundleShortVersionString</key>\n\t<string> 3.4.1 </string>").as_deref(), Some("3.4.1"));
        assert_eq!(plist_version("<key>CFBundleVersion</key><string>3.3.0</string>"), None);
    }

    #[test]
    fn names_beside_the_bundle() {
        assert_eq!(previous_of(Path::new("/Applications/Forge.app")), PathBuf::from("/Applications/Forge.previous.app"));
        assert_eq!(binary(Path::new("/Applications/Forge.app")), PathBuf::from("/Applications/Forge.app/Contents/MacOS/forge"));
    }

    #[test]
    fn an_unpacked_bundle_is_checked_before_anything_moves() {
        let d = dir();
        let t = d.join("tmp");
        std::fs::create_dir_all(&t).unwrap();
        assert!(check_unpacked(&t, "3.3.0").is_err(), "empty");
        app(&t.join("Forge.app"), "3.2.9", "new");
        assert_eq!(check_unpacked(&t, "3.3.0").unwrap_err(), "the downloaded Forge.app is version 3.2.9, not 3.3.0");
        std::fs::remove_dir_all(t.join("Forge.app")).unwrap();
        app(&t.join("Forge.app"), "3.3.0", "new");
        assert_eq!(check_unpacked(&t, "3.3.0").unwrap(), t.join("Forge.app"));
        std::fs::remove_file(binary(&t.join("Forge.app"))).unwrap();
        assert!(check_unpacked(&t, "3.3.0").unwrap_err().contains("no program"));
        let _ = std::fs::remove_dir_all(d);
    }

    /// The whole swap and the way back on a fake `/Applications`.
    #[test]
    fn the_bundle_is_swapped_whole_and_can_go_back() {
        let d = dir();
        let bundle = d.join("Forge.app");
        app(&bundle, "3.2.4", "old");
        // An older kept copy from the update before is replaced.
        app(&d.join("Forge.previous.app"), "3.2.0", "older");
        let t = d.join(".forge-update-1");
        app(&t.join("Forge.app"), "3.3.0", "new");
        let new = check_unpacked(&t, "3.3.0").unwrap();
        let previous = swap(&new, &bundle).unwrap();
        assert_eq!(previous, d.join("Forge.previous.app"));
        assert_eq!(std::fs::read_to_string(binary(&bundle)).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(binary(&previous)).unwrap(), "old");
        assert!(!new.exists());
        restore(&bundle, &previous).unwrap();
        assert_eq!(std::fs::read_to_string(binary(&bundle)).unwrap(), "old");
        assert!(!previous.exists() && !d.join("Forge.failed.app").exists(), "the failed bundle is deleted");
        assert!(restore(&bundle, &previous).is_err(), "nothing kept, nothing changes");
        assert_eq!(std::fs::read_to_string(binary(&bundle)).unwrap(), "old");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_failed_swap_leaves_the_old_bundle_in_place() {
        let d = dir();
        let bundle = d.join("Forge.app");
        app(&bundle, "3.2.4", "old");
        assert!(swap(&d.join("missing/Forge.app"), &bundle).is_err());
        assert_eq!(std::fs::read_to_string(binary(&bundle)).unwrap(), "old");
        let _ = std::fs::remove_dir_all(d);
    }
}
