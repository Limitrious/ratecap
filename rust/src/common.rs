//! Shared basics: the settings file, file names and small helpers.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value};

use crate::console;

pub const MIB: u64 = 1_048_576;
/// The settings from config.json. It is the same file as in the Python version.
pub type Config = Map<String, Value>;

/// Where config.json and the output folder are: next to the program, or in the folder RATECAP_HOME names.
pub fn base_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::var_os("RATECAP_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)))
            .unwrap_or_else(|| PathBuf::from("."))
    })
}

pub fn load_config() -> Config {
    let text = std::fs::read_to_string(base_dir().join("config.json")).unwrap_or_default();
    match serde_json::from_str(&text) {
        Ok(Value::Object(map)) => map,
        _ => Config::new(),
    }
}

pub fn save_config(config: &Config) {
    let text = serde_json::to_string_pretty(config).unwrap_or_default();
    if std::fs::write(base_dir().join("config.json"), text).is_err() {
        console::print("[yellow]Warning: could not save config[/yellow]");
    }
}

/// A free path in `folder`; `ext` has the dot. It is reserved right away with an empty file, so two jobs at once never
/// collide. Every caller replaces that file with the real one.
pub fn unique_path(folder: &Path, stem: &str, ext: &str) -> std::io::Result<PathBuf> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut path = folder.join(format!("{stem}{ext}"));
    let mut n = 1;
    while path.exists() {
        path = folder.join(format!("{stem}_{n}{ext}"));
        n += 1;
    }
    std::fs::File::create(&path)?;
    Ok(path)
}

/// Absolute path for something typed or dragged in (ffmpeg runs in another folder, so relative ones would break).
pub fn to_path(text: &str) -> PathBuf {
    let home = || std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let path = match text.strip_prefix('~') {
        Some("") => home().unwrap_or_else(|| text.into()),
        Some(rest) if rest.starts_with(['/', '\\']) => match home() {
            Some(h) => h.join(&rest[1..]),
            None => text.into(),
        },
        _ => PathBuf::from(text),
    };
    let full = std::path::absolute(&path).unwrap_or(path);
    // "a/../b": absolute() leaves the dots in on Linux
    let mut out = PathBuf::new();
    for part in full.components() {
        if part == std::path::Component::ParentDir {
            out.pop();
        } else {
            out.push(part);
        }
    }
    out
}

/// The file name for showing it.
pub fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

pub fn stem_of(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

/// The extension in lower case with the dot, "" if there is none.
pub fn ext_of(path: &Path) -> String {
    path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default()
}

pub fn file_size(path: &Path) -> u64 {
    path.metadata().map(|m| m.len()).unwrap_or(0)
}

/// Give `to` the same file date as `from`.
pub fn copy_file_date(from: &Path, to: &Path) {
    let Ok(meta) = from.metadata() else { return };
    let Ok(modified) = meta.modified() else { return };
    let times = std::fs::FileTimes::new().set_modified(modified).set_accessed(meta.accessed().unwrap_or(modified));
    let _ = std::fs::File::options().write(true).open(to).and_then(|f| f.set_times(times));
}

/// Look for a program in PATH.
pub fn which(name: &str) -> Option<PathBuf> {
    which_all(name).into_iter().next()
}

/// Every program with this name in PATH, in that order.
pub fn which_all(name: &str) -> Vec<PathBuf> {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let program = dir.join(&name);
        if program.is_file() && !found.contains(&program) {
            found.push(program);
        }
    }
    found
}

pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

/// Threads for ONE ffmpeg when `workers` of them run at once, so together they don't oversubscribe the CPU.
pub fn ffmpeg_threads(workers: usize) -> usize {
    (cpu_count() / workers.max(1)).max(1)
}

// ── reading and writing numbers ──

/// "1h 02m", "3m 05s" or "9s"
pub fn fmt_secs(sec: f64) -> String {
    let sec = sec.max(0.0).round() as u64;
    let (h, m, s) = (sec / 3600, sec / 60 % 60, sec % 60);
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

pub fn fmt_bytes(n: u64) -> String {
    if n >= 1024 * MIB {
        format!("{:.2} GiB", n as f64 / (1024 * MIB) as f64)
    } else {
        format!("{:.2} MiB", n as f64 / MIB as f64)
    }
}

/// "1:23" or "1:02:03"
pub fn fmt_duration(sec: f64) -> String {
    let sec = sec.max(0.0) as u64;
    let (h, m, s) = (sec / 3600, sec / 60 % 60, sec % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// A position in a file, with a decimal only when there is one: 1:23 or 1:23.5
pub fn fmt_time(sec: f64) -> String {
    let tenths = (sec.max(0.0) * 10.0).round() as u64;
    let whole = fmt_duration((tenths / 10) as f64);
    if tenths % 10 > 0 {
        format!("{whole}.{}", tenths % 10)
    } else {
        whole
    }
}

pub fn fmt_rate(bps: f64) -> String {
    if bps >= 1e6 {
        format!("{:.1} Mb/s", bps / 1e6)
    } else {
        format!("{:.0} kb/s", bps / 1e3)
    }
}

/// A number with at most `digits` decimals and no zeros at the end.
pub fn short_number(x: f64, digits: usize) -> String {
    let s = format!("{x:.digits$}");
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

/// A target size the way a person would write it: 25 MiB, 1.5 MiB, 500 KB.
pub fn fmt_size(n: u64) -> String {
    if n % 1_000_000 == 0 && n % MIB != 0 {
        format!("{} MB", n / 1_000_000)
    } else if n >= MIB {
        format!("{} MiB", short_number(n as f64 / MIB as f64, 2))
    } else {
        format!("{} KB", short_number(n as f64 / 1000.0, 1))
    }
}

/// Bytes for a typed size: "500 KB", "1.5", "25mb", "0.5 GiB". A bare number is MiB. None if it isn't a size.
/// KB/MB/GB are the decimal units, the smaller reading, so the file also fits a limit that meant KiB/MiB/GiB.
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim().to_lowercase();
    let end = text.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ',')).unwrap_or(text.len());
    let number = plain_number(&text[..end])?;
    let unit = match text[end..].trim_start() {
        "" | "mib" => MIB,
        "b" => 1,
        "k" | "kb" => 1000,
        "kib" => 1024,
        "m" | "mb" => 1_000_000,
        "g" | "gb" => 1_000_000_000,
        "gib" => 1024 * MIB,
        _ => return None,
    };
    let n = (number * unit as f64) as u64;
    (n >= 1000).then_some(n)
}

/// Seconds for a typed position: "83", "1:23", "1:02:03.5". None if it isn't one.
pub fn parse_time(text: &str) -> Option<f64> {
    let text = text.trim().replace(',', ".");
    let parts: Vec<&str> = text.split(':').collect();
    let (last, first) = parts.split_last()?;
    if first.len() > 2 || first.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let mut sec = 0.0;
    for p in first {
        sec = sec * 60.0 + p.parse::<f64>().ok()?;
    }
    let last = last.strip_suffix('.').filter(|p| !p.is_empty() && !p.contains('.')).unwrap_or(last);
    Some(sec * 60.0 + plain_number(last)?)
}

/// "12", "1.5", "1,5" or ".5", but not "1e5", "-1" or "1."
fn plain_number(text: &str) -> Option<f64> {
    let text = text.replace(',', ".");
    let ok = text.bytes().all(|b| b.is_ascii_digit() || b == b'.') && text.ends_with(|c: char| c.is_ascii_digit());
    if ok { text.parse().ok() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        for (text, n) in [("25", 25 * MIB), ("1.5", 1_572_864), ("1,5 MiB", 1_572_864), ("500 KB", 500_000), ("25mb", 25_000_000),
                          ("0.5 GiB", 512 * MIB), (" 10 m ", 10_000_000), (".5", MIB / 2)] {
            assert_eq!(parse_size(text), Some(n), "{text}");
        }
        for text in ["", "abc", "0", "5 b", "-3", "1.2.3", "10 xb", "1.", "1 0"] {
            assert_eq!(parse_size(text), None, "{text}");
        }
        for (n, text) in [(25 * MIB, "25 MiB"), (1_572_864, "1.5 MiB"), (500_000, "500 KB"), (25_000_000, "25 MB"), (100 * MIB, "100 MiB")] {
            assert_eq!(fmt_size(n), text);
            assert_eq!(parse_size(text), Some(n));
        }
    }

    #[test]
    fn times() {
        for (text, sec) in [("83", 83.0), ("1:23", 83.0), ("1:02:03.5", 3723.5), ("0:00", 0.0), ("1,5", 1.5), ("2.", 2.0), (".5", 0.5)] {
            assert_eq!(parse_time(text), Some(sec), "{text}");
        }
        for text in ["", "abc", "1:2:3:4", "-5", ":30", "1:", "1..", "."] {
            assert_eq!(parse_time(text), None, "{text}");
        }
        assert_eq!((fmt_time(83.0).as_str(), fmt_time(83.46).as_str(), fmt_time(3723.0).as_str()), ("1:23", "1:23.5", "1:02:03"));
        assert_eq!((fmt_secs(9.4).as_str(), fmt_secs(185.0).as_str(), fmt_secs(3720.0).as_str()), ("9s", "3m 05s", "1h 02m"));
    }

    #[test]
    fn names_are_never_used_twice() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..3).map(|_| name_of(&unique_path(dir.path(), "a", ".mp4").unwrap())).collect();
        assert_eq!(names, ["a.mp4", "a_1.mp4", "a_2.mp4"]);
    }
}
