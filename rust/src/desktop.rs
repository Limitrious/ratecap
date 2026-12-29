//! Small jobs for the operating system: open a folder, put files on the clipboard, the Send to menu.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::common::{base_dir, which};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const JOB_TIMEOUT: Duration = Duration::from_secs(30);

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

/// Windows: helper programs don't open a console window.
fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Runs a program and waits for it, at most `timeout`. True if it exited well. Nothing it prints is shown.
fn run_ok(cmd: &mut Command, input: Option<&[u8]>, timeout: Duration) -> bool {
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else { return false };
    if let (Some(data), Some(mut pipe)) = (input, child.stdin.take()) {
        let _ = pipe.write_all(data);
    }
    wait_ok(&mut child, timeout)
}

fn wait_ok(child: &mut Child, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Runs a PowerShell script. Paths go in as environment variables, so nothing in a file name is taken as code.
fn powershell(script: &str, env: &[(&str, String)]) -> bool {
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script]);
    for (name, value) in env {
        cmd.env(name, value);
    }
    hide_window(&mut cmd);
    run_ok(&mut cmd, None, JOB_TIMEOUT)
}

/// Show a folder, or a file selected in its folder, in the file manager.
pub fn open_folder(path: &Path) -> bool {
    spawn_open(path).is_ok()
}

#[cfg(windows)]
fn spawn_open(path: &Path) -> std::io::Result<Child> {
    // explorer is not hidden: it is the window the person asked for
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new("explorer");
    if path.is_dir() {
        cmd.arg(path);
    } else {
        // explorer wants exactly this quoting
        cmd.raw_arg(format!("/select,\"{}\"", path.display()));
    }
    cmd.spawn()
}

#[cfg(target_os = "macos")]
fn spawn_open(path: &Path) -> std::io::Result<Child> {
    let mut cmd = Command::new("open");
    if !path.is_dir() {
        cmd.arg("-R");
    }
    cmd.arg(path).spawn()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn spawn_open(path: &Path) -> std::io::Result<Child> {
    let folder = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
    Command::new("xdg-open").arg(folder).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
}

pub fn can_copy_files(count: usize) -> bool {
    if cfg!(windows) {
        true
    } else if cfg!(target_os = "macos") {
        count == 1
    } else if env_set("WAYLAND_DISPLAY") {
        which("wl-copy").is_some()
    } else if env_set("DISPLAY") {
        which("xclip").is_some()
    } else {
        false
    }
}

/// The file's address the way Python's Path.as_uri writes it: percent-encoded, except letters, digits and _.-~/
fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Put the files themselves on the clipboard, the same as Ctrl+C on them in the file manager.
pub fn copy_files(paths: &[PathBuf]) -> bool {
    if cfg!(windows) {
        // a Windows file name can't contain |
        let joined = paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("|");
        return powershell(
            r"$ErrorActionPreference = 'Stop'; Set-Clipboard -LiteralPath ($env:RATECAP_FILES -split '\|')",
            &[("RATECAP_FILES", joined)],
        );
    }
    let Some(first) = paths.first() else { return false };
    if cfg!(target_os = "macos") {
        let mut cmd = Command::new("osascript");
        cmd.args(["-e", "on run argv", "-e", "set the clipboard to (POSIX file (item 1 of argv))", "-e", "end run"])
            .arg(first);
        return run_ok(&mut cmd, None, JOB_TIMEOUT);
    }
    if !paths.iter().all(|p| p.is_absolute()) {
        return false;
    }
    let uris: String = paths.iter().map(|p| format!("{}\r\n", file_uri(p))).collect();
    let mut cmd = if env_set("WAYLAND_DISPLAY") {
        let mut c = Command::new("wl-copy");
        c.args(["--type", "text/uri-list"]);
        c
    } else {
        let mut c = Command::new("xclip");
        c.args(["-selection", "clipboard", "-t", "text/uri-list"]);
        c
    };
    run_ok(&mut cmd, Some(uris.as_bytes()), JOB_TIMEOUT)
}

/// Windows: a "ratecap" entry in the right-click Send to menu. Returns the shortcut's path, None if it failed.
/// It is a shortcut and not a .cmd file, because those trip over names with & or % in them.
pub fn add_to_send_to() -> Option<PathBuf> {
    if !cfg!(windows) || !env_set("APPDATA") {
        return None;
    }
    let appdata = PathBuf::from(std::env::var_os("APPDATA")?);
    let link = appdata.join("Microsoft").join("Windows").join("SendTo").join("ratecap.lnk");
    let exe = std::env::current_exe().ok()?;
    let ok = powershell(
        "$ErrorActionPreference = 'Stop'; \
         $s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:RATECAP_LINK); \
         $s.TargetPath = $env:RATECAP_EXE; $s.WorkingDirectory = $env:RATECAP_DIR; $s.Save()",
        &[
            ("RATECAP_LINK", link.display().to_string()),
            ("RATECAP_EXE", exe.display().to_string()),
            ("RATECAP_DIR", base_dir().display().to_string()),
        ],
    );
    (ok && link.exists()).then_some(link)
}

/// Windows: (left, top) for a new window of width `w` next to the one in use, or else in the top right corner of its screen.
#[cfg(windows)]
pub fn beside_active_window(w: i32) -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};

    // SAFETY: plain Win32 calls, each given a pointer to a local struct of the right type and size.
    unsafe {
        let window = GetForegroundWindow();
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(window, &mut rect) == 0 {
            return None;
        }
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        let work = info.rcWork;
        Some(spot_beside((rect.left, rect.top, rect.right), (work.left, work.top, work.right), w))
    }
}

#[cfg(not(windows))]
pub fn beside_active_window(_w: i32) -> Option<(i32, i32)> {
    None
}

/// (left, top) for a window of width `w`. `window` and `screen` are (left, top, right).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn spot_beside(window: (i32, i32, i32), screen: (i32, i32, i32), w: i32) -> (i32, i32) {
    const TITLE_BAR: i32 = 40;
    let top = window.1.max(screen.1) + TITLE_BAR;
    if window.2 + w <= screen.2 {
        return (window.2, top);
    }
    if window.0 - w >= screen.0 {
        return (window.0 - w, top);
    }
    (screen.0.max(screen.2 - w), screen.1 + TITLE_BAR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beside_the_window_when_it_fits() {
        assert_eq!(spot_beside((100, 100, 500), (0, 0, 1000), 300), (500, 140));
    }

    #[test]
    fn left_of_the_window_when_the_right_is_full() {
        assert_eq!(spot_beside((800, 100, 1000), (0, 0, 1000), 300), (500, 140));
    }

    #[test]
    fn top_right_of_the_screen_when_neither_side_fits() {
        assert_eq!(spot_beside((0, 0, 200), (0, 0, 1000), 2000), (0, 40));
        assert_eq!(spot_beside((100, 500, 700), (0, 0, 800), 500), (300, 40));
    }

    #[test]
    fn file_addresses_are_encoded_like_python() {
        assert_eq!(file_uri(Path::new("/a b/c#1.mp4")), "file:///a%20b/c%231.mp4");
        assert_eq!(file_uri(Path::new("/x/é.txt")), "file:///x/%C3%A9.txt");
    }

    #[cfg(unix)]
    #[test]
    fn a_job_that_hangs_is_stopped() {
        let start = Instant::now();
        assert!(!run_ok(&mut Command::new("sleep").arg("5"), None, Duration::from_millis(200)));
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(run_ok(&mut Command::new("true"), None, Duration::from_secs(5)));
        assert!(!run_ok(&mut Command::new("false"), None, Duration::from_secs(5)));
    }
}
