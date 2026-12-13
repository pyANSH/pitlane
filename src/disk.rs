//! Free space of the drives holding some folders (kept from the removed resource monitor): the storage guard, the
//! updater and the setup doctor read it. Linux/WSL read /proc/self/mounts and statvfs, Windows asks the drive.

use std::path::{Path, PathBuf};

const GB: u64 = 1 << 30;

/// Bytes as people read them: "12 GB", "3.4 GB", "512 MB".
pub fn gb(b: u64) -> String {
    let g = b as f64 / GB as f64;
    if g >= 10.0 { format!("{g:.0} GB") } else if g >= 1.0 { format!("{g:.1} GB") } else { format!("{} MB", b / (1 << 20)) }
}


/// The drive holding a folder: a name people know, its size and free space (bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drive {
    pub id: String,
    pub label: String,
    pub total: u64,
    pub free: u64,
}

/// Inside WSL: `/` is WSL's own virtual disk, which lives on a Windows drive. Told from the kernel's release
/// (`…-microsoft-standard-WSL2`) or WSL's own variables, never only from the interop entry (systemd-binfmt can clear
/// it, and then Forge would stop looking at the Windows drive).
pub fn in_wsl() -> bool {
    cfg!(target_os = "linux") && wsl_from(&std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default(), &|k| std::env::var_os(k).is_some())
}

/// [`in_wsl`] from the kernel release and which variables are set (pure).
pub fn wsl_from(osrelease: &str, has_var: &dyn Fn(&str) -> bool) -> bool {
    osrelease.to_ascii_lowercase().contains("microsoft") || has_var("WSL_DISTRO_NAME") || has_var("WSL_INTEROP")
}

/// `/mnt/c` in WSL is Windows' C: drive; `/` (and macOS' data volume) is the main drive, or WSL's own disk; anything
/// else is "Other drive" with only the last part of where it's mounted.
#[cfg(unix)]
pub fn nice_mount(m: &str, wsl: bool) -> String {
    let b = m.as_bytes();
    if b.len() == 6 && m.starts_with("/mnt/") && b[5].is_ascii_lowercase() {
        return format!("{}: drive (Windows)", (b[5] as char).to_ascii_uppercase());
    }
    if m == "/" || m == "/System/Volumes/Data" {
        return if wsl { "Linux disk (WSL)".into() } else { "Main drive".into() };
    }
    match m.rsplit('/').find(|x| !x.is_empty()) {
        Some(last) => format!("Other drive ({last})"),
        None => "Other drive".into(),
    }
}

/// The mount point holding `path`: the longest mount point (from /proc/self/mounts lines) that contains it.
#[cfg(any(target_os = "linux", test))]
pub fn mount_of(mounts: &str, path: &str) -> Option<String> {
    mounts
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .map(|m| m.replace("\\040", " "))
        .filter(|m| m == "/" || path == m || path.starts_with(&format!("{m}/")))
        .max_by_key(|m| m.len())
}

/// What tells drives apart, cheaply (no free-space call): the device id on Unix, the drive root on Windows.
#[cfg(unix)]
fn drive_key(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(std::fs::metadata(path).ok()?.dev().to_string())
}

#[cfg(unix)]
fn drive_at(path: &Path, id: String, mounts: &str, wsl: bool) -> Option<Drive> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let frag = if s.f_frsize > 0 { s.f_frsize as u64 } else { s.f_bsize as u64 };
    let total = s.f_blocks as u64 * frag;
    let free = s.f_bavail as u64 * frag;
    #[cfg(target_os = "linux")]
    let label = {
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        mount_of(mounts, &canon.to_string_lossy()).map(|m| nice_mount(&m, wsl)).unwrap_or_else(|| nice_mount("/", wsl))
    };
    #[cfg(not(target_os = "linux"))]
    let label = {
        let _ = (mounts, wsl);
        let mut f: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut f) } == 0 {
            let raw: Vec<u8> = f.f_mntonname.iter().take_while(|x| **x != 0).map(|x| *x as u8).collect();
            nice_mount(&String::from_utf8_lossy(&raw), false)
        } else {
            "Main drive".into()
        }
    };
    Some(Drive { id, label, total, free })
}

#[cfg(windows)]
fn drive_key(path: &Path) -> Option<String> {
    match path.components().next()? {
        std::path::Component::Prefix(p) => Some(format!("{}\\", p.as_os_str().to_string_lossy()).to_lowercase()),
        _ => None,
    }
}

#[cfg(windows)]
fn drive_at(path: &Path, id: String, _mounts: &str, _wsl: bool) -> Option<Drive> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use std::path::Prefix::{Disk, VerbatimDisk};
    let std::path::Component::Prefix(p) = path.components().next()? else { return None };
    let root = format!("{}\\", p.as_os_str().to_string_lossy());
    let w: Vec<u16> = std::ffi::OsStr::new(&root).encode_wide().chain([0]).collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return None;
    }
    let label = match p.kind() {
        Disk(l) | VerbatimDisk(l) => format!("{}: drive", (l as char).to_ascii_uppercase()),
        _ => "Network drive".into(),
    };
    Some(Drive { id, label, total, free: avail })
}

#[cfg(not(any(unix, windows)))]
fn drive_key(_: &Path) -> Option<String> {
    None
}

#[cfg(not(any(unix, windows)))]
fn drive_at(_: &Path, _: String, _: &str, _: bool) -> Option<Drive> {
    None
}

/// The drive holding `path` (one free-space call).
pub fn free_at(path: &Path) -> Option<Drive> {
    let wsl = in_wsl();
    let mounts = if cfg!(target_os = "linux") { std::fs::read_to_string("/proc/self/mounts").unwrap_or_default() } else { String::new() };
    drive_at(path, drive_key(path)?, &mounts, wsl)
}

/// `reg.exe query HKCU\...\Lxss /s` output: the drive letters of these distros' BasePaths, in their order (the
/// ones present). Docker Desktop's own disks are the `docker-desktop` / `docker-desktop-data` entries.
pub fn lxss_drives(reg: &str, distros: &[&str]) -> Vec<char> {
    let mut out = vec![];
    for d in distros {
        if let Some(c) = lxss_drive(reg, d)
            && !out.contains(&c)
        {
            out.push(c);
        }
    }
    out
}

/// `reg.exe query HKCU\...\Lxss /s` output: the drive letter of `distro`'s BasePath (where its virtual disk lives).
pub fn lxss_drive(reg: &str, distro: &str) -> Option<char> {
    let mut name: Option<String> = None;
    let mut base: Option<String> = None;
    let mut found = None;
    let mut flush = |name: &mut Option<String>, base: &mut Option<String>| {
        if found.is_none() && name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(distro)) {
            found = base.as_deref().and_then(|b| {
                let b = b.trim_start_matches(r"\\?\");
                let c = b.chars().next()?;
                (c.is_ascii_alphabetic() && b[1..].starts_with(':')).then(|| c.to_ascii_lowercase())
            });
        }
        *name = None;
        *base = None;
    };
    for l in reg.lines() {
        let t = l.trim();
        if t.starts_with("HKEY_") {
            flush(&mut name, &mut base);
            continue;
        }
        let mut f = t.split_whitespace();
        match (f.next(), f.next()) {
            (Some("DistributionName"), Some("REG_SZ")) => name = Some(f.collect::<Vec<_>>().join(" ")),
            (Some("BasePath"), Some(ty)) if ty.starts_with("REG_") => base = Some(f.collect::<Vec<_>>().join(" ")),
            _ => {}
        }
    }
    flush(&mut name, &mut base);
    found
}

/// The Windows drives under WSL's disks, as mounted here: this distro's, Docker Desktop's (`docker-desktop`,
/// `docker-desktop-data`, under `%LOCALAPPDATA%\Docker\wsl`) when present, and C: always (Windows itself). From the
/// registry's `Lxss` key through interop (5 s at most). Only drives mounted here are listed. Kept once found; an
/// empty answer (`/mnt/c` not mounted yet, interop off) is never kept: asked again next time.
pub fn wsl_host_drives() -> Vec<PathBuf> {
    static FOUND: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    kept_once_found(&FOUND, || {
        let distro = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
        let mut c = std::process::Command::new("reg.exe");
        c.args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss", "/s"]);
        let reg = crate::supervisor::run_capture(&mut c, std::time::Duration::from_secs(5)).ok().filter(|(code, _)| *code == 0).map(|x| x.1).unwrap_or_default();
        host_drive_paths(&reg, &distro, &|p| p.is_dir())
    })
}

/// The kept answer, or `find`'s when nothing was found yet (kept only when it found something).
pub fn kept_once_found(cache: &std::sync::Mutex<Vec<PathBuf>>, find: impl FnOnce() -> Vec<PathBuf>) -> Vec<PathBuf> {
    let known = cache.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !known.is_empty() {
        return known;
    }
    let found = find();
    if !found.is_empty() {
        *cache.lock().unwrap_or_else(|e| e.into_inner()) = found.clone();
    }
    found
}

/// [`wsl_host_drives`] without the registry call: this distro's drive first, then Docker Desktop's, then C:.
pub fn host_drive_paths(reg: &str, distro: &str, mounted: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut letters = lxss_drives(reg, &[distro, "docker-desktop-data", "docker-desktop"]);
    if !letters.contains(&'c') {
        letters.push('c');
    }
    letters.into_iter().map(|l| PathBuf::from(format!("/mnt/{l}"))).filter(|p| mounted(p)).collect()
}

/// The drives of Forge's data folder and of each project folder, each drive once: (drive, holds Forge's data, how
/// many projects are on it). One free-space call per drive; the mount table is read once. In WSL, the Windows drive
/// that holds WSL's own disk is always listed (a full one stops WSL too).
pub fn drives(data: &Path, projects: &[PathBuf]) -> Vec<(Drive, bool, usize)> {
    let wsl = in_wsl();
    let mounts = if cfg!(target_os = "linux") { std::fs::read_to_string("/proc/self/mounts").unwrap_or_default() } else { String::new() };
    let hosts = if wsl { wsl_host_drives() } else { vec![] };
    // (folder, Forge's data, a project)
    let mut list: Vec<(&Path, bool, bool)> = vec![(data, true, false)];
    list.extend(projects.iter().map(|p| (p.as_path(), false, true)));
    list.extend(hosts.iter().map(|h| (h.as_path(), false, false)));
    let mut out: Vec<(Drive, bool, usize)> = vec![];
    for (path, is_data, is_project) in list {
        let Some(key) = drive_key(path) else { continue };
        let i = match out.iter().position(|x| x.0.id == key) {
            Some(i) => i,
            None => {
                let Some(d) = drive_at(path, key, &mounts, wsl) else { continue };
                out.push((d, false, 0));
                out.len() - 1
            }
        };
        out[i].1 |= is_data;
        out[i].2 += usize::from(is_project);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WSL is known from the kernel or WSL's variables even when the interop entry is gone; the Windows drive list is
    /// only kept once something was found (item 6 of the storage guard review).
    #[test]
    fn wsl_is_seen_and_an_empty_drive_list_is_never_kept() {
        let none = |_: &str| false;
        assert!(wsl_from("6.18.58.1-microsoft-standard-WSL2\n", &none));
        assert!(wsl_from("4.4.0-19041-Microsoft", &none));
        assert!(!wsl_from("6.8.0-45-generic", &none));
        assert!(wsl_from("6.8.0-45-generic", &|k| k == "WSL_INTEROP"));
        assert!(wsl_from("", &|k| k == "WSL_DISTRO_NAME"));
        let cache = std::sync::Mutex::new(vec![]);
        let calls = std::cell::Cell::new(0);
        assert!(kept_once_found(&cache, || { calls.set(calls.get() + 1); vec![] }).is_empty());
        assert!(kept_once_found(&cache, || { calls.set(calls.get() + 1); vec![] }).is_empty());
        assert_eq!(calls.get(), 2, "asked again while nothing was found");
        assert_eq!(kept_once_found(&cache, || { calls.set(calls.get() + 1); vec![PathBuf::from("/mnt/c")] }), vec![PathBuf::from("/mnt/c")]);
        assert_eq!(kept_once_found(&cache, || { calls.set(calls.get() + 1); vec![] }), vec![PathBuf::from("/mnt/c")]);
        assert_eq!(calls.get(), 3, "kept once found");
    }

    #[test]
    fn mounts_and_names() {
        let m = "/dev/sdd / ext4 rw 0 0\nC:\\134 /mnt/c 9p rw 0 0\n/dev/sde /home/me/My\\040Disk ext4 rw 0 0\n";
        assert_eq!(mount_of(m, "/home/me/code"), Some("/".into()));
        assert_eq!(mount_of(m, "/mnt/c/Users/x"), Some("/mnt/c".into()));
        assert_eq!(mount_of(m, "/mnt/cc"), Some("/".into()));
        assert_eq!(mount_of(m, "/home/me/My Disk/a"), Some("/home/me/My Disk".into()));
        assert_eq!(nice_mount("/mnt/c", true), "C: drive (Windows)");
        assert_eq!(nice_mount("/", false), "Main drive");
        assert_eq!(nice_mount("/", true), "Linux disk (WSL)");
        // No paths but the last part.
        assert_eq!(nice_mount("/home/me/My Disk", false), "Other drive (My Disk)");
    }

    #[test]
    fn wsl_disk_drive_from_the_registry() {
        let reg = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Lxss\r\n    DefaultDistribution    REG_SZ    {e271}\r\n\r\n\
HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Lxss\\{227e}\r\n    DistributionName    REG_SZ    fsck-helper\r\n    BasePath    REG_SZ    C:\\Users\\me\\wsl-fsck-helper\\disk\r\n\r\n\
HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Lxss\\{e271}\r\n    BasePath    REG_EXPAND_SZ    \\\\?\\D:\\WSL\\Ubuntu 20.04\r\n    DistributionName    REG_SZ    Ubuntu-20.04\r\n";
        assert_eq!(lxss_drive(reg, "Ubuntu-20.04"), Some('d'));
        assert_eq!(lxss_drive(reg, "fsck-helper"), Some('c'));
        assert_eq!(lxss_drive(reg, "Debian"), None);
        assert_eq!(lxss_drive("", "x"), None);
        // Docker Desktop's disks on another drive: watched too; C: always.
        let dd = format!("{reg}HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Lxss\\{{dd}}\r\n    DistributionName    REG_SZ    docker-desktop-data\r\n    BasePath    REG_SZ    E:\\Docker\\wsl\\data\r\n");
        assert_eq!(lxss_drives(&dd, &["Ubuntu-20.04", "docker-desktop-data", "docker-desktop"]), vec!['d', 'e']);
        let all = |_: &Path| true;
        assert_eq!(host_drive_paths(&dd, "Ubuntu-20.04", &all), vec![PathBuf::from("/mnt/d"), PathBuf::from("/mnt/e"), PathBuf::from("/mnt/c")]);
        assert_eq!(host_drive_paths("", "x", &all), vec![PathBuf::from("/mnt/c")]);
        let only_c = |p: &Path| p == Path::new("/mnt/c");
        assert_eq!(host_drive_paths(&dd, "Ubuntu-20.04", &only_c), vec![PathBuf::from("/mnt/c")]);
    }

    #[cfg(unix)]
    #[test]
    fn drives_once_each() {
        let tmp = std::env::temp_dir();
        let d = drives(&tmp, &[tmp.join("a-folder-that-isnt-there"), tmp.clone(), tmp.clone()]);
        let mine = d.iter().find(|x| x.1).expect("the data folder's drive");
        assert_eq!(mine.2, 2);
        assert!(mine.0.total > 0);
        // In WSL, C: is always there.
        if in_wsl() && Path::new("/mnt/c").is_dir() {
            assert!(d.iter().any(|x| x.0.label == "C: drive (Windows)"), "{d:?}");
        }
    }
}
