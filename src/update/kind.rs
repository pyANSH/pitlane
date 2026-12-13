//! How this copy of Forge was installed, and so how (or whether) it can replace itself. Every update and rollback
//! decision starts here. The detection and the choice of a release file are pure: the probe (exe path, environment,
//! "can I write there") is handed in, so every case is tested on any system.

use super::mf::{FileEntry, Manifest};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    /// Windows, installed by Forge's setup: the next setup replaces it.
    WindowsSetup,
    /// Windows, a forge.exe unpacked anywhere.
    WindowsLoose,
    /// Linux (or WSL), a binary in a folder this user can write: the tarball or the WSL sidecar.
    LinuxLoose,
    /// Linux, a binary in a folder this user can't write: a system package (the .deb).
    LinuxPackage,
    /// Linux, run from an AppImage. `file` is the .AppImage itself (`$APPIMAGE`), not the temporary mount it runs from.
    AppImage { file: PathBuf, writable: bool },
    /// macOS, the binary inside `<bundle>/Contents/MacOS/`. `writable`: the bundle and its folder can be renamed.
    MacApp { bundle: PathBuf, writable: bool },
    /// macOS, a bare binary.
    MacLoose,
    /// Any other system.
    Other,
}

/// What the detection looks at. Everything comes from outside, so tests describe any computer.
pub struct Probe<'a> {
    pub os: &'a str,
    pub exe: &'a Path,
    /// `$APPIMAGE` and `$APPDIR`, set by the AppImage runtime.
    pub appimage: Option<&'a Path>,
    pub appdir: Option<&'a Path>,
    pub writable: &'a dyn Fn(&Path) -> bool,
    pub is_file: &'a dyn Fn(&Path) -> bool,
}

pub fn install_kind(p: &Probe) -> InstallKind {
    match p.os {
        "windows" => {
            if installed_by_setup(p.exe, p.is_file) {
                InstallKind::WindowsSetup
            } else {
                InstallKind::WindowsLoose
            }
        }
        "linux" => {
            // `$APPIMAGE` alone isn't enough: a terminal opened from another AppImage (an editor) passes it on to
            // every program started there. Only a Forge running inside the mount `$APPDIR` names is an AppImage Forge.
            if let (Some(file), Some(dir)) = (p.appimage, p.appdir)
                && file.is_absolute()
                && dir.is_absolute()
                && p.exe.starts_with(dir)
                && (p.is_file)(file)
            {
                let writable = file.parent().is_some_and(|d| (p.writable)(d));
                return InstallKind::AppImage { file: file.to_path_buf(), writable };
            }
            match p.exe.parent() {
                Some(d) if (p.writable)(d) => InstallKind::LinuxLoose,
                _ => InstallKind::LinuxPackage,
            }
        }
        "macos" => match bundle_of(p.exe) {
            Some(bundle) => {
                let writable = (p.writable)(&bundle) && bundle.parent().is_some_and(|d| (p.writable)(d));
                InstallKind::MacApp { bundle, writable }
            }
            None => InstallKind::MacLoose,
        },
        _ => InstallKind::Other,
    }
}

/// `/Applications/Forge.app` for `/Applications/Forge.app/Contents/MacOS/forge`.
pub fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    let is_app = bundle.extension().is_some_and(|x| x.eq_ignore_ascii_case("app"));
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents" && is_app).then(|| bundle.to_path_buf())
}

/// Forge's own folder when this copy came from the installer (a copy unpacked anywhere has no uninstaller beside it).
pub fn installed_by_setup(exe: &Path, is_file: &dyn Fn(&Path) -> bool) -> bool {
    // The path may come from Windows (`C:\...`) or be seen from inside WSL (`/mnt/c/...`).
    let text = exe.to_string_lossy();
    let folder = match text.rfind(['/', '\\']) {
        Some(i) => &text[..i],
        None => return false,
    };
    let sep = if text.contains('\\') { '\\' } else { '/' };
    let folder_ok = is_file(Path::new(&format!("{folder}{sep}unins000.exe")));
    let shared = text.to_ascii_lowercase().contains("program files");
    folder_ok && !shared
}

/// This computer, as it is now.
pub fn this_install() -> InstallKind {
    let Ok(exe) = super::own_exe() else { return InstallKind::Other };
    // macOS reports the path it was started by; a symlink to the bundle's binary is still the bundle.
    let exe = if cfg!(target_os = "macos") { std::fs::canonicalize(&exe).unwrap_or(exe) } else { exe };
    let appimage = std::env::var_os("APPIMAGE").map(PathBuf::from);
    let appdir = std::env::var_os("APPDIR").map(PathBuf::from);
    install_kind(&Probe {
        os: std::env::consts::OS,
        exe: &exe,
        appimage: appimage.as_deref(),
        appdir: appdir.as_deref(),
        writable: &dir_writable,
        is_file: &|p| p.is_file(),
    })
}

/// The path that starts Forge again later: a long-lived child (the engine, an autostart entry, an MCP or hook command
/// written into an agent's settings) must use this, never `current_exe()`, because an AppImage runs from a temporary
/// mount that disappears when it exits. (Not called in this file's module yet: the callers belong to other parts.)
#[allow(dead_code)]
pub fn launch_path() -> std::io::Result<PathBuf> {
    match this_install() {
        InstallKind::AppImage { file, .. } => Ok(file),
        _ => super::own_exe(),
    }
}

/// Can this user create a file in `dir`? Asked by trying, which also catches read-only mounts.
pub fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".forge-write-test-{}", std::process::id()));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(e) => e.kind() == std::io::ErrorKind::AlreadyExists,
    }
}

// choosing the release file ---------------------------------------------------------------------------------------------

/// What this computer installs from a release.
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    /// The Windows installer.
    Setup(FileEntry),
    /// A Linux binary renamed over this one (or the WSL engine, with the Windows installer beside it).
    Binary(FileEntry),
    /// A new .AppImage renamed over `file`.
    AppImage { new: FileEntry, file: PathBuf },
    /// The zipped Forge.app that replaces `bundle`.
    MacApp { zip: FileEntry, bundle: PathBuf },
}

pub const BY_HAND: &str = "This copy of Forge wasn't installed with the installer, so it can't update itself. Install the new version by hand.";
pub const MOVE_FIRST: &str = "Move Forge to Applications first: it can't update itself where it is now.";
pub const CANT_THERE: &str = "Forge can't replace itself there: download the new version.";

/// Where the release file comes from for each kind, or the one sentence that says why this computer installs by hand.
pub fn choose(kind: &InstallKind, m: &Manifest, arch: &str, window: bool) -> Result<Pick, String> {
    let v = &m.version;
    let find = |os: &str, role: &str| m.files.iter().find(|f| f.os == os && f.arch == arch && f.role == role).cloned();
    let missing = || format!("Release {v} has no build for this computer.");
    match kind {
        InstallKind::WindowsSetup => find("windows", "setup").map(Pick::Setup).ok_or_else(missing),
        InstallKind::WindowsLoose | InstallKind::MacLoose => Err(BY_HAND.into()),
        InstallKind::Other => Err("Forge can't update itself on this system yet. Install the new version by hand.".into()),
        InstallKind::LinuxLoose => find("linux", if window { "window" } else { "engine" }).map(Pick::Binary).ok_or_else(missing),
        InstallKind::LinuxPackage => Err(format!("Forge {v} is out. This Forge was installed as a system package, so it can't replace itself: install the new .deb.")),
        InstallKind::AppImage { writable: false, .. } => Err(format!("Forge {v} is out, but Forge can't replace its AppImage in that folder: download the new AppImage.")),
        InstallKind::AppImage { file, .. } => find("linux", "appimage").map(|new| Pick::AppImage { new, file: file.clone() }).ok_or_else(missing),
        InstallKind::MacApp { bundle, writable: false } => Err(format!("Forge {v} is out. {}", mac_blocked(bundle))),
        InstallKind::MacApp { bundle, .. } => find("macos", "app").map(|zip| Pick::MacApp { zip, bundle: bundle.clone() }).ok_or_else(missing),
    }
}

/// A bundle Forge can't rename. Run straight from the disk image or from the copy macOS moves aside on first open
/// (App Translocation): it isn't installed yet. Anywhere else: this user may not change that folder.
pub fn mac_blocked(bundle: &Path) -> &'static str {
    let s = bundle.to_string_lossy();
    if s.contains("/AppTranslocation/") || s.starts_with("/Volumes/") { MOVE_FIRST } else { CANT_THERE }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(os: &str, exe: &str, appimage: Option<(&str, &str)>, writable: &[&str], files: &[&str]) -> InstallKind {
        let w: Vec<PathBuf> = writable.iter().map(PathBuf::from).collect();
        let f: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        let (ai, ad) = (appimage.map(|x| PathBuf::from(x.0)), appimage.map(|x| PathBuf::from(x.1)));
        install_kind(&Probe { os, exe: Path::new(exe), appimage: ai.as_deref(), appdir: ad.as_deref(), writable: &|p| w.iter().any(|x| x == p), is_file: &|p| f.iter().any(|x| x == p) })
    }

    #[test]
    fn every_kind_of_install_is_told_apart() {
        use InstallKind::*;
        let unins = r"C:\Users\a\AppData\Local\Programs\Forge\unins000.exe";
        assert_eq!(probe("windows", r"C:\Users\a\AppData\Local\Programs\Forge\forge.exe", None, &[], &[unins]), WindowsSetup);
        assert_eq!(probe("windows", r"C:\Users\a\Downloads\forge\forge.exe", None, &[], &[unins]), WindowsLoose);
        assert_eq!(probe("windows", r"C:\Program Files\Forge\forge.exe", None, &[], &[r"C:\Program Files\Forge\unins000.exe"]), WindowsLoose, "a machine-wide install isn't this user's to replace");
        assert_eq!(probe("linux", "/home/a/.local/bin/forge", None, &["/home/a/.local/bin"], &[]), LinuxLoose);
        assert_eq!(probe("linux", "/usr/bin/forge", None, &[], &[]), LinuxPackage);
        assert_eq!(probe("linux", "/opt/forge/forge", None, &[], &[]), LinuxPackage);
        let ai = ("/home/a/Apps/Forge.AppImage", "/tmp/.mount_ForgeX1");
        assert_eq!(probe("linux", "/tmp/.mount_ForgeX1/usr/bin/forge", Some(ai), &["/home/a/Apps"], &[ai.0]), AppImage { file: ai.0.into(), writable: true });
        assert_eq!(probe("linux", "/tmp/.mount_ForgeX1/usr/bin/forge", Some(ai), &[], &[ai.0]), AppImage { file: ai.0.into(), writable: false });
        assert_eq!(probe("macos", "/Applications/Forge.app/Contents/MacOS/forge", None, &["/Applications", "/Applications/Forge.app"], &[]), MacApp { bundle: "/Applications/Forge.app".into(), writable: true });
        assert_eq!(probe("macos", "/Applications/Forge.app/Contents/MacOS/forge", None, &["/Applications/Forge.app"], &[]), MacApp { bundle: "/Applications/Forge.app".into(), writable: false }, "the folder must be writable too");
        assert_eq!(probe("macos", "/Users/a/bin/forge", None, &["/Users/a/bin"], &[]), MacLoose);
        assert_eq!(probe("macos", "/Users/a/Forge.app/forge", None, &[], &[]), MacLoose, "not in Contents/MacOS");
        assert_eq!(probe("freebsd", "/usr/local/bin/forge", None, &[], &[]), Other);
    }

    #[test]
    fn appimage_only_counts_for_the_forge_inside_that_mount() {
        // A terminal started from another AppImage passes its variables on to a loose Forge started there.
        let other = ("/home/a/Apps/Editor.AppImage", "/tmp/.mount_EditorQ");
        assert_eq!(probe("linux", "/home/a/.local/bin/forge", Some(other), &["/home/a/.local/bin", "/home/a/Apps"], &[other.0]), InstallKind::LinuxLoose);
        // A file that isn't there any more, or a relative path: not trusted.
        let gone = ("/home/a/Apps/Forge.AppImage", "/tmp/.mount_F");
        assert_eq!(probe("linux", "/tmp/.mount_F/usr/bin/forge", Some(gone), &["/tmp/.mount_F/usr/bin"], &[]), InstallKind::LinuxLoose);
        let rel = ("Forge.AppImage", "/tmp/.mount_F");
        assert_eq!(probe("linux", "/tmp/.mount_F/usr/bin/forge", Some(rel), &[], &["Forge.AppImage"]), InstallKind::LinuxPackage);
    }

    #[test]
    fn the_setup_folder_check_reads_wsl_paths_too() {
        let f = |p: &Path| p == Path::new("/mnt/c/Users/a/AppData/Local/Programs/Forge/unins000.exe");
        assert!(installed_by_setup(Path::new("/mnt/c/Users/a/AppData/Local/Programs/Forge/forge.exe"), &f));
        assert!(!installed_by_setup(Path::new("/mnt/c/Users/a/Downloads/forge.exe"), &f));
        assert!(!installed_by_setup(Path::new("forge.exe"), &f));
    }

    fn release() -> Manifest {
        let names = [
            "forge-3.3.0-windows-x86_64-setup.exe",
            "forge-linux-x86_64",
            "forge-linux-x86_64-window",
            "forge-linux-aarch64",
            "forge-linux-aarch64-window",
            "forge-3.3.0-linux-x86_64.AppImage",
            "forge-3.3.0-linux-aarch64.AppImage",
            "forge_3.3.0_amd64.deb",
            "forge_3.3.0_arm64.deb",
            "forge-3.3.0-macos-aarch64-app.zip",
            "forge-3.3.0-macos-x86_64-app.zip",
            "forge-3.3.0-macos-aarch64.dmg",
            "forge-3.3.0-macos-x86_64.dmg",
            "forge-3.3.0-android.apk",
        ];
        let files = names
            .iter()
            .map(|n| {
                let (os, arch, role) = super::super::mf::describe(n, "3.3.0").unwrap_or_else(|| panic!("{n} not described"));
                FileEntry { name: n.to_string(), os: os.into(), arch: arch.into(), role: role.into(), size: 1, sha256: "a".repeat(64) }
            })
            .collect();
        Manifest { v: 1, version: "3.3.0".into(), files }
    }

    fn name(p: Result<Pick, String>) -> String {
        match p.unwrap() {
            Pick::Setup(f) | Pick::Binary(f) | Pick::AppImage { new: f, .. } | Pick::MacApp { zip: f, .. } => f.name,
        }
    }

    #[test]
    fn each_computer_takes_the_file_made_for_it() {
        use InstallKind::*;
        let m = release();
        assert_eq!(name(choose(&WindowsSetup, &m, "x86_64", true)), "forge-3.3.0-windows-x86_64-setup.exe");
        assert_eq!(name(choose(&LinuxLoose, &m, "x86_64", true)), "forge-linux-x86_64-window");
        assert_eq!(name(choose(&LinuxLoose, &m, "x86_64", false)), "forge-linux-x86_64");
        assert_eq!(name(choose(&LinuxLoose, &m, "aarch64", true)), "forge-linux-aarch64-window");
        let ai = AppImage { file: "/h/Forge.AppImage".into(), writable: true };
        assert_eq!(name(choose(&ai, &m, "x86_64", true)), "forge-3.3.0-linux-x86_64.AppImage");
        assert_eq!(name(choose(&ai, &m, "aarch64", false)), "forge-3.3.0-linux-aarch64.AppImage", "an AppImage engine takes the AppImage");
        let mac = MacApp { bundle: "/Applications/Forge.app".into(), writable: true };
        assert_eq!(name(choose(&mac, &m, "aarch64", true)), "forge-3.3.0-macos-aarch64-app.zip");
        assert_eq!(name(choose(&mac, &m, "x86_64", true)), "forge-3.3.0-macos-x86_64-app.zip");
        match choose(&mac, &m, "aarch64", true).unwrap() {
            Pick::MacApp { bundle, .. } => assert_eq!(bundle, PathBuf::from("/Applications/Forge.app")),
            other => panic!("{other:?}"),
        }
        // An older release without these files: a plain sentence, no attempt.
        let old = Manifest { v: 1, version: "3.2.4".into(), files: m.files.iter().filter(|f| matches!(f.role.as_str(), "setup" | "window" | "engine")).cloned().collect() };
        assert_eq!(choose(&mac, &old, "aarch64", true), Err("Release 3.2.4 has no build for this computer.".into()));
        assert_eq!(choose(&ai, &old, "x86_64", true), Err("Release 3.2.4 has no build for this computer.".into()));
    }

    #[test]
    fn computers_that_cant_replace_themselves_get_one_plain_sentence() {
        use InstallKind::*;
        let m = release();
        let deb = choose(&LinuxPackage, &m, "x86_64", true).unwrap_err();
        assert_eq!(deb, "Forge 3.3.0 is out. This Forge was installed as a system package, so it can't replace itself: install the new .deb.");
        assert_eq!(choose(&WindowsLoose, &m, "x86_64", true).unwrap_err(), BY_HAND);
        assert_eq!(choose(&MacLoose, &m, "aarch64", true).unwrap_err(), BY_HAND);
        assert!(choose(&AppImage { file: "/opt/Forge.AppImage".into(), writable: false }, &m, "x86_64", true).unwrap_err().contains("download the new AppImage"));
        let dmg = MacApp { bundle: "/Volumes/Forge 3.2.4/Forge.app".into(), writable: false };
        assert_eq!(choose(&dmg, &m, "aarch64", true).unwrap_err(), format!("Forge 3.3.0 is out. {MOVE_FIRST}"));
        let moved = MacApp { bundle: "/private/var/folders/x/T/AppTranslocation/1234/d/Forge.app".into(), writable: false };
        assert_eq!(choose(&moved, &m, "aarch64", true).unwrap_err(), format!("Forge 3.3.0 is out. {MOVE_FIRST}"));
        let locked = MacApp { bundle: "/Applications/Forge.app".into(), writable: false };
        assert_eq!(choose(&locked, &m, "aarch64", true).unwrap_err(), format!("Forge 3.3.0 is out. {CANT_THERE}"));
        // An external drive that can be written to is a fine place.
        let ext = MacApp { bundle: "/Volumes/Work/Apps/Forge.app".into(), writable: true };
        assert!(choose(&ext, &m, "aarch64", true).is_ok());
    }

    #[test]
    fn writable_is_asked_by_trying() {
        let d = std::env::temp_dir().join(format!("forge-kind-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        std::fs::create_dir_all(&d).unwrap();
        assert!(dir_writable(&d));
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "the probe file is gone");
        assert!(!dir_writable(&d.join("missing")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro = d.join("ro");
            std::fs::create_dir(&ro).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            // root writes anywhere; everyone else is refused.
            if unsafe { libc::geteuid() } != 0 {
                assert!(!dir_writable(&ro));
            }
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_test_binary_is_a_loose_install_here() {
        if cfg!(target_os = "linux") && std::env::var_os("APPIMAGE").is_none() {
            assert_eq!(this_install(), InstallKind::LinuxLoose);
            assert_eq!(launch_path().unwrap(), super::super::own_exe().unwrap());
        }
    }
}
