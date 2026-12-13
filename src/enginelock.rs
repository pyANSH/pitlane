//! One engine per data folder. The engine writes `engine.lock` (`<pid> <port> <start ms>`, owner-only) into its data
//! folder when it starts and holds an exclusive lock on it for its whole life (Unix: `flock`; Windows: the file stays
//! open without write sharing). Another engine that finds a live one there (pid alive AND its port answers health)
//! does not start, and the CLI/window talk to the port in the file instead of guessing one. A lock whose pid is gone,
//! or whose port no longer answers, is stale and taken over. `holder` names the process that really holds the lock:
//! the window's engine check (`windowid::engine_id`) trusts only that process.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const NAME: &str = "engine.lock";

/// The lock this engine holds, for its life.
static HELD: Mutex<Option<std::fs::File>> = Mutex::new(None);

fn file(data: &Path) -> PathBuf {
    data.join(NAME)
}

fn parse(text: &str) -> Option<(u32, u16)> {
    let mut it = text.split_whitespace();
    let pid = it.next()?.parse().ok()?;
    let port = it.next()?.parse().ok().filter(|p| *p > 0)?;
    Some((pid, port))
}

pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks the process exists. EPERM means it exists but isn't ours.
        unsafe { libc::kill(pid as i32, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        const STILL_ACTIVE: u32 = 259;
        // SAFETY: plain handle open/query/close.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE;
            CloseHandle(h);
            ok
        }
    }
}

fn answers(port: u16) -> bool {
    crate::client::Client::new(port).is_forge(std::time::Duration::from_secs(3))
}

/// The live engine of this data folder: its pid and port. None when there is no lock or it is stale.
pub fn running(data: &Path) -> Option<(u32, u16)> {
    running_with(data, &pid_alive, &answers)
}

fn running_with(data: &Path, alive: &dyn Fn(u32) -> bool, health: &dyn Fn(u16) -> bool) -> Option<(u32, u16)> {
    let (pid, port) = read(data)?;
    (alive(pid) && health(port)).then_some((pid, port))
}

fn read(data: &Path) -> Option<(u32, u16)> {
    parse(&std::fs::read_to_string(file(data)).ok()?)
}

/// Opens the lock file and takes the exclusive lock. Ok(None): another process holds it.
fn take(data: &Path) -> std::io::Result<Option<std::fs::File>> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let f = o.open(file(data))?;
        // SAFETY: flock on a descriptor we own.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let x = std::io::Error::last_os_error();
            return if x.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(None) } else { Err(x) };
        }
        Ok(Some(f))
    }
    #[cfg(windows)]
    {
        const FILE_SHARE_READ: u32 = 1;
        const SHARING_VIOLATION: i32 = 32;
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, FILE_SHARE_READ);
        match o.open(file(data)) {
            Ok(f) => Ok(Some(f)),
            Err(x) if x.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
            Err(x) => Err(x),
        }
    }
}

/// Some process holds the lock right now (an engine of this version or later).
pub fn locked(data: &Path) -> bool {
    if HELD.lock().unwrap().is_some() && read(data).is_some_and(|(pid, _)| pid == std::process::id()) {
        return true;
    }
    file(data).exists() && matches!(take(data), Ok(None))
}

/// The process that holds the lock: on Linux the kernel's own record (`/proc/locks`) for this file must name the pid
/// the file names; elsewhere the lock is held and the file's pid is alive.
pub fn holder(data: &Path) -> Option<u32> {
    let (pid, _) = read(data)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let ino = std::fs::metadata(file(data)).ok()?.ino();
        let locks = std::fs::read_to_string("/proc/locks").ok()?;
        let held = locks.lines().filter(|l| !l.contains("->")).any(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            f.len() >= 6 && f[1] == "FLOCK" && f[3] == "WRITE" && f[4].parse::<u32>().ok() == Some(pid) && f[5].rsplit(':').next().and_then(|i| i.parse::<u64>().ok()) == Some(ino)
        });
        held.then_some(pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        (locked(data) && pid_alive(pid)).then_some(pid)
    }
}

/// An engine runs on this data folder: it holds the lock, or (an older engine) the lock file's pid answers.
pub fn engine_up(data: &Path) -> bool {
    locked(data) || running(data).is_some()
}

/// Stops the engine of this data folder (the one holding the lock, or the older kind the file names and that
/// answers) and waits until it is gone. Unix: SIGTERM, which runs the engine's own shutdown. Windows: terminated.
pub fn stop(data: &Path, wait: Duration) -> Result<(), String> {
    let Some(pid) = holder(data).or_else(|| running(data).map(|x| x.0)) else { return Ok(()) };
    if pid == std::process::id() {
        return Err("this is the engine".into());
    }
    #[cfg(unix)]
    // SAFETY: a signal to the pid that holds this data folder's lock.
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    #[cfg(windows)]
    // SAFETY: plain handle open/terminate/close.
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
    let end = Instant::now() + wait;
    while Instant::now() < end {
        if !pid_alive(pid) && !locked(data) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(format!("Forge's engine (pid {pid}) did not stop"))
}

/// Claims the data folder for this engine on `port`. Err names the live engine that holds it (its port). A live one
/// on the SAME port is the engine this one replaces (an update restart: the new one waits for its lock and the
/// port): not a conflict.
pub fn claim(data: &Path, port: u16) -> Result<(), String> {
    let f = claim_with(data, port, std::process::id(), &pid_alive, &answers, Duration::from_secs(30))?;
    *HELD.lock().unwrap() = f;
    Ok(())
}

/// Tests: claims as this process; the lock is held until the returned file is dropped.
#[cfg(test)]
pub fn claim_for_test(data: &Path, port: u16) -> Option<std::fs::File> {
    claim_with(data, port, std::process::id(), &|_| false, &|_| false, Duration::from_secs(1)).unwrap()
}

fn claim_with(data: &Path, port: u16, me: u32, alive: &dyn Fn(u32) -> bool, health: &dyn Fn(u16) -> bool, wait: Duration) -> Result<Option<std::fs::File>, String> {
    if let Some((pid, other)) = running_with(data, alive, health)
        && pid != me
        && other != port
    {
        return Err(format!("another Forge engine (pid {pid}) is already running on port {other} for this data folder ({}); use that one, or stop it first", data.display()));
    }
    let _ = std::fs::create_dir_all(data);
    let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let text = format!("{me} {port} {start}\n");
    let end = Instant::now() + wait;
    let held = loop {
        match take(data) {
            Ok(Some(f)) => break Some(f),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(200)),
            Ok(None) => {
                let who = read(data).map(|(p, _)| format!(" (pid {p})")).unwrap_or_default();
                return Err(format!("another Forge engine{who} holds this data folder ({}); use that one, or stop it first", data.display()));
            }
            // A file system without locks: as before, the file alone.
            Err(_) => break None,
        }
    };
    let err = |x: std::io::Error| format!("cannot write {}: {x}", file(data).display());
    match held {
        Some(mut f) => {
            use std::io::{Seek, Write};
            f.set_len(0).map_err(err)?;
            f.seek(std::io::SeekFrom::Start(0)).map_err(err)?;
            f.write_all(text.as_bytes()).map_err(err)?;
            let _ = f.sync_all();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            Ok(Some(f))
        }
        None => crate::api::write_owner_only(&file(data), text.as_bytes()).map(|_| None).map_err(err),
    }
}

/// Unix: puts this engine's lock back when another program replaced `engine.lock` (unlinked it and locked a file of
/// its own, to pass as the engine; REVIEW-1 M3): the other file goes, a new one is written and locked, and `holder`
/// names this engine again. True when it had to. Elsewhere the held file can't be replaced.
#[cfg(unix)]
pub fn reclaim(data: &Path) -> bool {
    reclaim_with(data, &mut HELD.lock().unwrap())
}

#[cfg(unix)]
fn reclaim_with(data: &Path, g: &mut Option<std::fs::File>) -> bool {
    {
        use std::io::{Read, Seek};
        use std::os::unix::fs::MetadataExt;
        let Some(held) = g.as_mut() else { return false };
        let Ok(mine) = held.metadata() else { return false };
        let ours = std::fs::symlink_metadata(file(data)).is_ok_and(|m| m.file_type().is_file() && (m.dev(), m.ino()) == (mine.dev(), mine.ino()));
        if ours {
            return false;
        }
        let mut text = String::new();
        let _ = held.seek(std::io::SeekFrom::Start(0));
        let _ = held.read_to_string(&mut text);
        let _ = std::fs::remove_file(file(data));
        let Ok(Some(mut f)) = take(data) else { return true };
        use std::io::Write;
        let _ = f.set_len(0);
        let _ = f.write_all(text.as_bytes());
        let _ = f.sync_all();
        *g = Some(f);
        true
    }
}

/// Removes the lock when it is ours (a later engine's lock stays).
pub fn release(data: &Path) {
    if read(data).is_some_and(|(pid, _)| pid == std::process::id()) {
        // Windows: our handle doesn't share delete; close it first.
        let held = HELD.lock().unwrap().take();
        drop(held);
        let _ = std::fs::remove_file(file(data));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: Duration = Duration::from_millis(300);

    fn tmp(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-lock-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_live_engine_on_another_port_blocks_a_second_one() {
        let d = tmp("live");
        claim_with(&d, 7422, 100, &|_| true, &|_| true, W).unwrap();
        let e = claim_with(&d, 7421, 200, &|_| true, &|_| true, W).unwrap_err();
        assert!(e.contains("7422") && e.contains("pid 100"), "{e}");
        assert_eq!(running_with(&d, &|_| true, &|_| true), Some((100, 7422)));
        assert!(std::fs::read_to_string(file(&d)).unwrap().starts_with("100 7422 "));
    }

    #[test]
    fn a_stale_lock_is_taken_over() {
        let d = tmp("stale");
        claim_with(&d, 7422, 100, &|_| true, &|_| true, W).unwrap();
        // Dead pid.
        claim_with(&d, 7421, 200, &|_| false, &|_| true, W).unwrap();
        assert_eq!(read(&d), Some((200, 7421)));
        // Pid reused by something else: the port doesn't answer.
        claim_with(&d, 7430, 300, &|_| true, &|_| false, W).unwrap();
        assert_eq!(read(&d), Some((300, 7430)));
        assert_eq!(running_with(&d, &|_| false, &|_| true), None);
        // Older engines wrote two fields.
        std::fs::write(file(&d), "42 7420\n").unwrap();
        assert_eq!(read(&d), Some((42, 7420)));
    }

    #[test]
    fn the_engine_being_replaced_on_the_same_port_does_not_block() {
        let d = tmp("same");
        claim_with(&d, 7422, 100, &|_| true, &|_| true, W).unwrap();
        claim_with(&d, 7422, 200, &|_| true, &|_| true, W).unwrap();
        assert_eq!(read(&d), Some((200, 7422)));
    }

    #[test]
    fn garbage_is_stale_and_release_only_removes_our_own() {
        let d = tmp("junk");
        std::fs::write(file(&d), "nonsense").unwrap();
        assert_eq!(running_with(&d, &|_| true, &|_| true), None);
        claim_with(&d, 7422, 1, &|_| true, &|_| true, W).unwrap();
        release(&d);
        assert!(file(&d).exists());
        let held = claim_with(&d, 7499, std::process::id(), &|_| false, &|_| false, W).unwrap();
        drop(held);
        release(&d);
        assert!(!file(&d).exists());
        assert!(pid_alive(std::process::id()));
    }

    #[cfg(unix)]
    #[test]
    fn a_held_lock_is_exclusive_owner_only_and_names_its_holder() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("held");
        // A looser file from before is tightened.
        std::fs::write(file(&d), "").unwrap();
        std::fs::set_permissions(file(&d), std::fs::Permissions::from_mode(0o644)).unwrap();
        let held = claim_with(&d, 7422, std::process::id(), &|_| false, &|_| false, W).unwrap();
        assert!(held.is_some());
        assert_eq!(std::fs::metadata(file(&d)).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(locked(&d));
        assert_eq!(holder(&d), Some(std::process::id()));
        // Even with the file saying it's stale, a second claim can't take a held lock.
        let e = claim_with(&d, 7423, 200, &|_| false, &|_| false, W).unwrap_err();
        assert!(e.contains("holds this data folder"), "{e}");
        // The file naming another pid: that pid holds nothing.
        std::fs::write(file(&d), "1 7422 0\n").unwrap();
        assert_eq!(holder(&d), None);
        drop(held);
        // Another test's child forked before it exec'd shares the descriptor for a moment: wait that out.
        let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while locked(&d) && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!locked(&d));
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_lock_file_is_taken_back() {
        let d = tmp("reclaim");
        let mut held = claim_with(&d, 7422, std::process::id(), &|_| false, &|_| false, W).unwrap();
        assert!(!reclaim_with(&d, &mut held), "nothing changed");
        // Another program unlinks the lock and locks a file of its own that names it.
        std::fs::remove_file(file(&d)).unwrap();
        let theirs = take(&d).unwrap().unwrap();
        std::fs::write(file(&d), "1 7999 0\n").unwrap();
        assert_eq!(holder(&d), None);
        assert!(reclaim_with(&d, &mut held));
        assert_eq!(read(&d), Some((std::process::id(), 7422)));
        assert_eq!(holder(&d), Some(std::process::id()));
        drop(theirs);
        assert!(!reclaim_with(&d, &mut held));
    }
}
