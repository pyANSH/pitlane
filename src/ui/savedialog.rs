//! The save dialog for "Export as a file": the person picks the file, the window sends that path. There is no text
//! field for a path, and an export request can't be built without a path the dialog returned (`Picked`). The window
//! never reads a value: the engine writes the file.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// A path the person picked in the dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct Picked(String);

impl Picked {
    /// The dialog's answer, carried back from the thread that showed it.
    pub fn from_dialog(path: &str) -> Picked {
        Picked(path.to_string())
    }

    /// The path as picked (what the window shows).
    pub fn shown(&self) -> &str {
        &self.0
    }

    /// The path as the engine needs it: the window on Windows with the engine in WSL picks `C:\...`; the engine reads
    /// `/mnt/c/...`.
    pub fn for_engine(&self, engine_in_wsl: bool) -> String {
        if engine_in_wsl { windows_to_wsl(&self.0) } else { self.0.clone() }
    }
}

pub fn windows_to_wsl(p: &str) -> String {
    let b = p.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') {
        return format!("/mnt/{}/{}", (b[0] as char).to_ascii_lowercase(), p[3..].replace('\\', "/"));
    }
    p.to_string()
}

/// The export request for a picked path (the project's own keys): the only way to build one.
pub fn export_body(env: &str, picked: &Picked, engine_in_wsl: bool, inherited: bool, overwrite: bool) -> Value {
    json!({"env": env, "layer": "project", "path": picked.for_engine(engine_in_wsl), "inherited": inherited, "overwrite": overwrite})
}

/// The dialog's answer text, as the picked path (nothing when the person cancelled).
fn parse(out: &str) -> Option<Picked> {
    let p = out.trim().trim_matches('"');
    (!p.is_empty()).then(|| Picked(p.to_string()))
}

/// (program, args) of each way to show a save dialog here, best first.
fn candidates(dir: &str, name: &str) -> Vec<(String, Vec<String>)> {
    let q = |s: &str| s.replace('\'', "''");
    let ps = |exe: &str| {
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.SaveFileDialog; $d.Title = 'Save the exported values'; $d.InitialDirectory = '{}'; $d.FileName = '{}'; $d.Filter = 'Env files (*.env)|*.env|All files (*.*)|*.*'; $d.OverwritePrompt = $true; if ($d.ShowDialog() -eq 'OK') {{ [Console]::Out.Write($d.FileName) }}",
            q(dir),
            q(name)
        );
        (exe.to_string(), vec!["-NoProfile".into(), "-STA".into(), "-Command".into(), script])
    };
    if cfg!(windows) {
        return vec![ps("powershell.exe")];
    }
    if cfg!(target_os = "macos") {
        let script = format!("POSIX path of (choose file name with prompt \"Save the exported values\" default name \"{}\" default location (POSIX file \"{}\"))", name.replace('"', ""), dir.replace('"', ""));
        return vec![("osascript".into(), vec!["-e".into(), script])];
    }
    let full = format!("{}/{}", dir.trim_end_matches('/'), name);
    let mut v = vec![
        ("zenity".to_string(), vec!["--file-selection".into(), "--save".into(), "--confirm-overwrite".into(), "--title=Save the exported values".into(), format!("--filename={full}")]),
        ("kdialog".to_string(), vec!["--getsavefilename".into(), full]),
    ];
    if crate::platform::in_wsl() {
        v.push(ps("powershell.exe"));
    }
    v
}

/// Shows the dialog and waits for it. `Ok(None)`: cancelled. Run it off the window's thread.
pub fn pick(dir: &str, name: &str) -> Result<Option<Picked>, String> {
    // Tests never put a dialog on anyone's screen.
    if cfg!(test) {
        return Err("tests don't open save dialogs".into());
    }
    let wsl = crate::platform::in_wsl();
    for (prog, args) in candidates(dir, name) {
        let mut c = Command::new(&prog);
        c.args(&args).stdin(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000);
        }
        let Ok(out) = c.output() else { continue };
        // A cancel prints nothing. Either way, with no path nothing is exported.
        let Some(p) = parse(&String::from_utf8_lossy(&out.stdout)) else { return Ok(None) };
        // The PowerShell dialog inside WSL answers with a Windows path: the engine runs here, so convert it back.
        if wsl
            && prog == "powershell.exe"
            && let Ok(o) = Command::new("wslpath").arg("-u").arg(p.shown()).output()
        {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !s.is_empty() {
                return Ok(Some(Picked(s)));
            }
        }
        return Ok(Some(p));
    }
    Err("Forge couldn't open a save dialog here. Install zenity or kdialog, then try again.".into())
}

/// Where the dialog opens: Downloads, else home.
pub fn start_dir() -> PathBuf {
    dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_needs_a_picked_path_and_carries_exactly_it() {
        let p = Picked::from_dialog("/home/me/Downloads/shop-dev.env");
        let b = export_body("dev", &p, false, true, false);
        assert_eq!(b, json!({"env": "dev", "layer": "project", "path": "/home/me/Downloads/shop-dev.env", "inherited": true, "overwrite": false}));
        // The window on Windows with the engine in WSL: the engine gets the path it can open.
        let w = Picked::from_dialog(r"C:\Users\me\Downloads\shop-dev.env");
        assert_eq!(export_body("prod", &w, true, false, true)["path"], "/mnt/c/Users/me/Downloads/shop-dev.env");
        assert_eq!(export_body("prod", &w, false, false, true)["path"], r"C:\Users\me\Downloads\shop-dev.env");
        // A cancel gives no path.
        assert_eq!(parse("  \n"), None);
        assert_eq!(parse("\"/a/b.env\"\n").unwrap().shown(), "/a/b.env");
    }

    #[test]
    fn windows_paths_become_wsl_paths() {
        assert_eq!(windows_to_wsl(r"C:\Users\me\Downloads\x.env"), "/mnt/c/Users/me/Downloads/x.env");
        assert_eq!(windows_to_wsl("d:/x.env"), "/mnt/d/x.env");
        assert_eq!(windows_to_wsl("/home/me/x.env"), "/home/me/x.env");
    }

    #[test]
    fn quotes_in_a_folder_name_stay_inside_the_script() {
        let all = candidates("/home/o'brien", "x.env");
        assert!(!all.is_empty());
        for (prog, args) in all {
            if prog == "powershell.exe" {
                assert!(args.last().unwrap().contains("o''brien"));
            }
        }
        assert!(pick("/tmp", "x.env").is_err(), "a test never shows a dialog");
    }
}
