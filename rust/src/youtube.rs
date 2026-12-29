//! YouTube links: reading them, asking what to download, and downloading with yt-dlp.
//! yt-dlp runs as a program: every `yt-dlp-rs` and `yt-dlp` in PATH is tried until one works.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::common::{fmt_duration, which, which_all};
use crate::console;
use crate::ffmpeg;
use crate::progress::{Lane, YT_TIP};
use crate::prompts::{self, choice};
use crate::types::{fail, Error, Result};

const YT_HOSTS: [&str; 5] = ["youtube.com", "www.youtube.com", "m.youtube.com", "music.youtube.com", "youtu.be"];
const VIDEO_HEIGHTS: [u32; 7] = [2160, 1440, 1080, 720, 480, 360, 240];
const BIG_PLAYLIST: usize = 50;
const INFO_TIMEOUT: Duration = Duration::from_secs(300);
const NOT_INSTALLED: &str = "yt-dlp is not installed";
const SILENT: &str = "stops without saying why, that copy is probably broken";

#[derive(Debug, Clone, PartialEq)]
pub struct Link { pub url: String, pub video_id: Option<String>, pub list_id: Option<String> }
#[derive(Debug, Clone)]
pub struct Entry { pub url: String, pub title: String }
/// What to download. `height` and `abr` are 0 for the best there is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quality { pub audio_only: bool, pub height: u32, pub abr: u32, pub compress: bool }
#[derive(Debug, Clone)]
pub struct Plan { pub entries: Vec<Entry>, pub folder: Option<String>, pub heights: Vec<u32>, pub duration: Option<f64>, pub quality: Quality }

/// Where a download reports what it is doing. `Lane` is the real one; tests use a recorder.
pub trait Progress {
    fn stage(&self, text: &str);
    fn tick(&self, frac: f64);
}

impl Progress for Lane {
    fn stage(&self, text: &str) {
        Lane::stage(self, text)
    }
    fn tick(&self, frac: f64) {
        Lane::tick(self, frac)
    }
}

/// Finds the programs with a name: the real `common::which_all`, or a fake one in tests.
type Lookup<'a> = &'a dyn Fn(&str) -> Vec<PathBuf>;

// ── links ──

pub fn parse_link(raw: &str) -> Option<Link> {
    let mut raw = raw.trim().to_string();
    let lower = raw.to_lowercase();
    if YT_HOSTS.iter().any(|h| lower.starts_with(&format!("{h}/"))) {
        raw = format!("https://{raw}");
    }
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..cut];
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host_port.split(':').next().unwrap_or("").to_ascii_lowercase();
    if !YT_HOSTS.contains(&host.as_str()) {
        return None;
    }
    let tail = rest[cut..].split('#').next().unwrap_or("");
    let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
    let values = query_values(query);
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let video_id = if host == "youtu.be" {
        parts.first().map(|s| s.to_string())
    } else if parts.first() == Some(&"watch") {
        first_value(&values, "v")
    } else if parts.len() >= 2 && ["shorts", "live", "embed", "v"].contains(&parts[0]) {
        Some(parts[1].to_string())
    } else {
        None
    };
    let list_id = first_value(&values, "list");
    if video_id.is_none() && list_id.is_none() {
        return None;
    }
    Some(Link { url: raw, video_id, list_id })
}

/// Query string pairs with the values decoded. Like Python's parse_qs, a pair with an empty value is left out.
fn query_values(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            let v = percent_decode(&v.replace('+', " "));
            (!v.is_empty()).then(|| (percent_decode(&k.replace('+', " ")), v))
        })
        .collect()
}

fn first_value(values: &[(String, String)], key: &str) -> Option<String> {
    values.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()))
            .flatten();
        match decoded {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn single_video_url(link: &Link) -> String {
    format!("https://www.youtube.com/watch?v={}", link.video_id.as_deref().unwrap_or(""))
}

/// A playlist title as a folder name: no Windows-forbidden characters, at most 100 characters, "playlist" if nothing is left.
pub fn sanitize_folder(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .take(100)
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() { "playlist".to_string() } else { trimmed.to_string() }
}

// ── running yt-dlp ──

/// The yt-dlp programs there are, the new one first.
fn ytdlp_programs(lookup: Lookup) -> Vec<PathBuf> {
    ["yt-dlp-rs", "yt-dlp"].iter().flat_map(|name| lookup(name)).collect()
}

/// Tries the programs in turn until one works. Ctrl+C is never retried.
/// An old yt-dlp.exe whose Python is gone fails without a word, so what another one says is worth more than that.
fn with_fallback<T>(programs: &[PathBuf], mut run: impl FnMut(&Path) -> Result<T>) -> Result<T> {
    let mut failed: Option<Error> = None;
    for program in programs {
        match run(program) {
            Ok(v) => return Ok(v),
            Err(Error::Interrupted) => return Err(Error::Interrupted),
            Err(e) if failed.is_none() || !is_silent(&e) => failed = Some(e),
            Err(_) => {}
        }
    }
    Err(failed.unwrap_or_else(|| Error::Other(NOT_INSTALLED.to_string())))
}

fn is_silent(e: &Error) -> bool {
    e.to_string().contains(SILENT)
}

/// Options every call gets: no config file, no warnings, no colors, and a JavaScript runtime when there is one.
fn base_args(lookup: Lookup) -> Vec<OsString> {
    let mut a: Vec<OsString> = crate::args!["--ignore-config", "--no-warnings", "--color", "never"];
    if lookup("deno").is_empty() {
        if !lookup("node").is_empty() {
            a.extend(crate::args!["--js-runtimes", "node"]);
        } else if !lookup("bun").is_empty() {
            a.extend(crate::args!["--js-runtimes", "bun"]);
        }
    }
    if cfg!(windows) {
        a.extend(crate::args!["--encoding", "utf-8"]);
    }
    a
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('\x1b') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        match tail.strip_prefix("\x1b[").and_then(|b| b.find('m').map(|m| (b, m))) {
            Some((body, m)) if body[..m].bytes().all(|c| c.is_ascii_digit() || c == b';') => rest = &body[m + 1..],
            _ => {
                out.push('\x1b');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The message for the person: the last ERROR line of yt-dlp's output, then the tip.
fn clean_err(program: &Path, stderr: &str) -> String {
    let plain = strip_ansi(stderr);
    let line = plain
        .lines()
        .rev()
        .find(|l| l.starts_with("ERROR:"))
        .or_else(|| plain.lines().rev().find(|l| !l.trim().is_empty()));
    let Some(line) = line else { return format!("{} {SILENT}", program.display()) };
    let msg: String = line.replace("ERROR: ", "").trim().chars().take(500).collect();
    format!("{msg}\n{YT_TIP}")
}

fn entry_title(e: &Value) -> String {
    e["title"].as_str().filter(|t| !t.is_empty()).or(e["id"].as_str()).unwrap_or("").to_string()
}

fn fetch_info_with(lookup: Lookup, url: &str, playlist: bool) -> Result<Value> {
    let programs = ytdlp_programs(lookup);
    let base = base_args(lookup);
    with_fallback(&programs, |program| {
        let mut a = base.clone();
        a.extend(crate::args!["-J"]);
        a.extend(if playlist {
            crate::args!["--flat-playlist", "--yes-playlist"]
        } else {
            crate::args!["--no-playlist"]
        });
        a.extend(crate::args!["--", url]);
        let out = ffmpeg::capture(&program.to_string_lossy(), &a, INFO_TIMEOUT)?;
        if !out.ok {
            return fail(clean_err(program, &out.stderr));
        }
        serde_json::from_str(&out.stdout).map_err(|e| Error::Other(format!("yt-dlp printed no video info ({e})\n{YT_TIP}")))
    })
}

/// The playlist's entries that have an id.
fn playlist_items(pl: &Value) -> Vec<Value> {
    pl["entries"].as_array().map(|list| list.iter().filter(|e| !e["id"].is_null()).cloned().collect()).unwrap_or_default()
}

/// Heights of the video formats, the short side of each (as YouTube's "1080p").
fn video_heights(info: &Value) -> Vec<u32> {
    let mut set = BTreeSet::new();
    for f in info["formats"].as_array().into_iter().flatten() {
        if matches!(f["vcodec"].as_str(), None | Some("none")) {
            continue;
        }
        let w = f["width"].as_u64().filter(|x| *x > 0);
        let h = f["height"].as_u64().filter(|x| *x > 0);
        let res = match (w, h) {
            (Some(w), Some(h)) => Some(w.min(h)),
            (None, Some(h)) => Some(h),
            _ => None,
        };
        if let Some(r) = res {
            set.insert(r as u32);
        }
    }
    set.into_iter().collect()
}

// ── the questions ──

/// None = go back to the input prompt.
pub fn youtube_flow(link: &Link) -> Result<Option<Plan>> {
    let lookup: Lookup = &which_all;
    if ytdlp_programs(lookup).is_empty() {
        console::print("[red]yt-dlp is not installed →[/red] https://github.com/aagedal/yt-dlp-rs/releases or https://github.com/yt-dlp/yt-dlp/releases (put it in PATH)");
        return Ok(None);
    }
    if which("deno").is_none() && which("node").is_none() && which("bun").is_none() {
        console::print("[dim]Tip: yt-dlp wants a JavaScript runtime (Deno recommended) for full YouTube support - some qualities may be missing without one.[/dim]");
    }

    let mut url = link.url.clone();
    let mut entries: Option<Vec<Entry>> = None;
    let mut folder = None;

    // ── playlist check ──
    if let Some(list_id) = link.list_id.clone() {
        let (items, pl) = match console::status("Reading playlist...", || fetch_info_with(lookup, &link.url, true)) {
            Ok(pl) => (playlist_items(&pl), pl),
            Err(Error::Interrupted) => return Err(Error::Interrupted),
            Err(e) => {
                if link.video_id.is_some() {
                    console::print(&format!(
                        "[yellow]Couldn't read the playlist - downloading just this video.[/yellow]\n[dim]{}[/dim]",
                        console::escape(&e.to_string())
                    ));
                    (Vec::new(), Value::Null)
                } else {
                    console::print(&format!("[red]Couldn't read the playlist:[/red] {}", console::escape(&e.to_string())));
                    return Ok(None);
                }
            }
        };

        if !items.is_empty() {
            let n = items.len();
            let title = pl["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("playlist").to_string();
            let kind = if list_id.starts_with("RD") || list_id.starts_with("UL") { "auto-generated mix" } else { "playlist" };
            console::print(&format!(
                "\n[bold yellow]! This link contains a whole {kind}:[/] {}  [bold]{n} videos[/]",
                console::escape(&title)
            ));
            console::print("[yellow]Downloading all of it can take a long time and a lot of disk space.[/yellow]");
            let mut whole = prompts::confirm("Download from the playlist?", false)?;
            let mut chosen = items.clone();
            if whole {
                let labels: Vec<String> = items
                    .iter()
                    .enumerate()
                    .map(|(i, e)| {
                        let name: String = entry_title(e).chars().take(70).collect();
                        let dur = e["duration"].as_f64().filter(|d| *d > 0.0).map(|d| format!("  ({})", fmt_duration(d))).unwrap_or_default();
                        format!("{:>3}. {name}{dur}", i + 1)
                    })
                    .collect();
                chosen = prompts::choose_items(&labels, "videos")?.into_iter().map(|i| items[i].clone()).collect();
                if chosen.len() > BIG_PLAYLIST {
                    whole = prompts::confirm(&format!("That's {} videos, are you really sure?", chosen.len()), false)?;
                }
                whole = whole && !chosen.is_empty();
            }
            if whole {
                entries = Some(
                    chosen
                        .iter()
                        .map(|e| Entry {
                            url: format!("https://www.youtube.com/watch?v={}", e["id"].as_str().unwrap_or("")),
                            title: entry_title(e),
                        })
                        .collect(),
                );
                folder = Some(sanitize_folder(&title));
            } else if link.video_id.is_some() {
                url = single_video_url(link);
                console::kv("Playlist", "removed from the link, downloading just the video");
            } else {
                console::print("[yellow]This link is a playlist only, there's no single video in it.[/yellow]");
                return Ok(None);
            }
        } else if link.video_id.is_some() {
            url = single_video_url(link);
        } else {
            console::print("[yellow]That playlist looks empty.[/yellow]");
            return Ok(None);
        }
    }

    // ── single video info ──
    let mut heights = Vec::new();
    let mut duration = None;
    let entries = match entries {
        Some(e) => e,
        None => {
            let info = match console::status("Reading video info...", || fetch_info_with(lookup, &url, false)) {
                Ok(info) => info,
                Err(Error::Interrupted) => return Err(Error::Interrupted),
                Err(e) => {
                    console::print(&format!("[red]Can't read that video:[/red] {}", console::escape(&e.to_string())));
                    return Ok(None);
                }
            };
            if info["is_live"].as_bool().unwrap_or(false) {
                console::print("[yellow]Live streams aren't supported.[/yellow]");
                return Ok(None);
            }
            let title = info["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("video").to_string();
            duration = info["duration"].as_f64();
            console::kv("Video", &format!("{}  [dim]({})[/]", console::escape(&title), fmt_duration(duration.unwrap_or(0.0))));
            heights = video_heights(&info);
            vec![Entry { url: url.clone(), title }]
        }
    };

    let Some(quality) = ask_quality(entries.len(), &heights, None, false)? else {
        return Ok(None);
    };
    Ok(Some(Plan { entries, folder, heights, duration, quality }))
}

/// Download mode, quality and whether to compress afterward. `resume` (an earlier answer) starts at the last question.
/// None = backed out of the first question (only possible with `can_back`).
pub fn ask_quality(entries: usize, heights: &[u32], resume: Option<Quality>, can_back: bool) -> Result<Option<Quality>> {
    let best = heights.iter().copied().max();
    let caps: Vec<u32> = VIDEO_HEIGHTS.iter().copied().filter(|&h| best.is_none_or(|b| h < b)).collect();
    let best_txt = match best {
        Some(b) => format!("Best available ({b}p)"),
        None => "Best available".to_string(),
    };
    let suffix = if entries == 1 { "" } else { "  (per video, lower if it has less)" };

    let mut audio: Option<bool> = resume.map(|r| r.audio_only);
    let mut height = resume.map_or(0, |r| r.height);
    let mut abr = resume.map_or(0, |r| r.abr);
    let mut compress = resume.map_or(true, |r| r.compress);
    let mut i: i32 = if resume.is_some() { 2 } else { 0 };

    while i < 3 {
        if i < 0 {
            return Ok(None);
        }
        let back_ok = i > 0 || can_back;
        // true when the person chose "<< Back" on this question
        let went_back = match i {
            0 => {
                let v = prompts::select_back(
                    "Download as",
                    vec![choice("Video (with audio)", false), choice("Audio only", true)],
                    back_ok,
                    audio.as_ref(),
                )?;
                match v {
                    Some(v) => {
                        audio = Some(v);
                        false
                    }
                    None => true,
                }
            }
            1 if audio == Some(true) => {
                let v = prompts::select_back(
                    "Audio quality",
                    vec![choice("Best available", 0u32), choice("Standard (up to 128 kbps)", 128), choice("Small (up to 64 kbps)", 64)],
                    back_ok,
                    Some(&abr),
                )?;
                match v {
                    Some(v) => {
                        abr = v;
                        height = 0;
                        false
                    }
                    None => true,
                }
            }
            1 => {
                let mut choices = vec![choice(format!("{best_txt}{suffix}"), 0u32)];
                choices.extend(caps.iter().map(|&h| choice(format!("{h}p{suffix}"), h)));
                let v = prompts::select_back("Video quality", choices, back_ok, Some(&height))?;
                match v {
                    Some(v) => {
                        height = v;
                        abr = 0;
                        false
                    }
                    None => true,
                }
            }
            _ => {
                let v = prompts::select_back(
                    "Compress it after downloading?",
                    vec![choice("Yes", true), choice("No", false)],
                    back_ok,
                    Some(&compress),
                )?;
                match v {
                    Some(v) => {
                        compress = v;
                        false
                    }
                    None => true,
                }
            }
        };
        i += if went_back { -1 } else { 1 };
    }

    Ok(Some(Quality { audio_only: audio.unwrap_or(false), height, abr, compress }))
}

// ── downloading ──

/// yt-dlp format options for the chosen mode and quality: (-f, -S).
fn build_selection(q: &Quality) -> (String, Option<String>) {
    if q.audio_only {
        let format = if q.abr > 0 { format!("bestaudio[abr<={}]/worstaudio/best", q.abr) } else { "bestaudio/best".to_string() };
        (format, None)
    } else {
        let cap = if q.height > 0 { format!("res:{}", q.height) } else { "res".to_string() };
        ("bv*+ba/b".to_string(), Some(format!("{cap},vcodec:h264,acodec:aac")))
    }
}

fn download_args(base: &[OsString], url: &str, dest_dir: &Path, prefix: &str, q: &Quality) -> Vec<OsString> {
    let mut a = base.to_vec();
    let (format, sort) = build_selection(q);
    a.extend(crate::args!["-f", format]);
    if let Some(sort) = sort {
        a.extend(crate::args!["-S", sort]);
    }
    a.extend(crate::args![
        "--no-playlist",
        "-P",
        dest_dir,
        "-o",
        format!("{}%(title).120s.%(ext)s", prefix.replace('%', "%%")),
        "--windows-filenames",
        "--merge-output-format",
        if q.compress { "mkv" } else { "mp4" },
    ]);
    if q.audio_only && !q.compress {
        let abr = if q.abr > 0 { q.abr } else { 192 };
        a.extend(crate::args!["-x", "--audio-format", "m4a", "--audio-quality", format!("{abr}K")]);
    }
    a.extend(crate::args![
        "--newline",
        "--progress",
        "--progress-template",
        "download:RC %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s",
        "--progress-template",
        "postprocess:PP",
        "--print",
        "after_move:FILE %(filepath)s",
        "--no-simulate",
        "--no-quiet",
        "--",
        url,
    ]);
    a
}

/// Reads yt-dlp's progress lines and reports them. "RC" lines are downloads, "PP" is post-processing, "FILE" the result.
struct Meter<'a> {
    progress: &'a dyn Progress,
    last_done: Option<f64>,
    processing: bool,
    file: Option<String>,
}

impl Meter<'_> {
    fn line(&mut self, line: &str) {
        if let Some(rest) = line.strip_prefix("RC ") {
            let parts: Vec<Option<f64>> = rest.split_whitespace().take(3).map(|x| x.parse().ok()).collect();
            let done = parts.first().copied().flatten().unwrap_or(0.0);
            let total = parts.get(1).copied().flatten().filter(|t| *t > 0.0).or(parts.get(2).copied().flatten().filter(|t| *t > 0.0));
            // a new stream (video, then audio) starts again from less than the last one
            if self.last_done.is_none_or(|prev| done < prev) {
                self.progress.stage("downloading");
            }
            self.last_done = Some(done);
            if let Some(total) = total {
                self.progress.tick((done / total).clamp(0.0, 1.0));
            }
        } else if line.trim() == "PP" {
            if !self.processing {
                self.processing = true;
                self.progress.stage("processing");
                self.progress.tick(0.99);
            }
        } else if let Some(path) = line.strip_prefix("FILE ") {
            self.file = Some(path.to_string());
        }
    }
}

pub fn download_one(url: &str, dest_dir: &Path, prefix: &str, q: &Quality, lane: &Lane) -> Result<PathBuf> {
    download_with(&which_all, url, dest_dir, prefix, q, lane)
}

fn download_with(lookup: Lookup, url: &str, dest_dir: &Path, prefix: &str, q: &Quality, progress: &dyn Progress) -> Result<PathBuf> {
    let programs = ytdlp_programs(lookup);
    let base = base_args(lookup);
    with_fallback(&programs, |program| {
        let args = download_args(&base, url, dest_dir, prefix, q);
        let mut meter = Meter { progress, last_done: None, processing: false, file: None };
        let ran = ffmpeg::run_lines(program, &args, |line| meter.line(line))?;
        if !ran.ok {
            return fail(clean_err(program, &ran.stderr));
        }
        match meter.file {
            Some(file) if Path::new(&file).is_file() => Ok(PathBuf::from(file)),
            _ => fail("Download finished but the file wasn't found"),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn links() {
        assert_eq!(parse_link("https://youtu.be/abc?list=PL1").unwrap().list_id.as_deref(), Some("PL1"));
        assert_eq!(parse_link("youtube.com/shorts/abc").unwrap().video_id.as_deref(), Some("abc"));
        assert!(parse_link("https://example.com/watch?v=abc").is_none());
        assert!(parse_link("C:\\clips\\a.mp4").is_none());
    }

    #[test]
    fn link_details() {
        let l = parse_link("https://www.youtube.com/watch?v=abc&list=PL2&index=3").unwrap();
        assert_eq!((l.video_id.as_deref(), l.list_id.as_deref()), (Some("abc"), Some("PL2")));
        assert_eq!(parse_link("https://www.youtube.com/watch?v=a%20b").unwrap().video_id.as_deref(), Some("a b"));
        assert_eq!(parse_link("https://m.youtube.com/watch?v=").map(|l| l.video_id), None);
        assert_eq!(parse_link("https://youtu.be/abc#t=5").unwrap().video_id.as_deref(), Some("abc"));
        assert_eq!(parse_link("HTTPS://WWW.YOUTUBE.COM/embed/xyz").unwrap().video_id.as_deref(), Some("xyz"));
        assert!(parse_link("https://www.youtube.com/").is_none());
        assert!(parse_link("https://youtube.com.evil.net/watch?v=abc").is_none());
        assert!(parse_link("  ").is_none());
    }

    #[test]
    fn folder_names() {
        assert_eq!(sanitize_folder("A/B: \"c\"?"), "A_B_ _c__");
        assert_eq!(sanitize_folder("...  "), "playlist");
        assert_eq!(sanitize_folder("tab\there"), "tab_here");
        assert_eq!(sanitize_folder(&"x".repeat(150)).chars().count(), 100);
    }

    #[test]
    fn heights_are_the_short_side() {
        let info: Value = serde_json::json!({"formats": [
            {"vcodec": "avc1", "width": 1920, "height": 1080},
            {"vcodec": "vp9", "width": 1080, "height": 1920},
            {"vcodec": "none", "width": 3840, "height": 2160},
            {"width": 640, "height": 360},
            {"vcodec": "avc1", "height": 480},
            {"vcodec": "avc1", "width": 640, "height": 0},
        ]});
        assert_eq!(video_heights(&info), vec![480, 1080]);
    }

    #[test]
    fn selection_and_arguments() {
        let video = Quality { audio_only: false, height: 720, abr: 0, compress: false };
        assert_eq!(build_selection(&video), ("bv*+ba/b".into(), Some("res:720,vcodec:h264,acodec:aac".into())));
        let audio = Quality { audio_only: true, height: 0, abr: 128, compress: false };
        assert_eq!(build_selection(&audio), ("bestaudio[abr<=128]/worstaudio/best".into(), None));

        let text = |q: &Quality| -> Vec<String> {
            download_args(&[], "https://www.youtube.com/watch?v=abc", Path::new("/out"), "50%", q)
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let args = text(&audio);
        let at = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
        assert_eq!(at("-o").as_deref(), Some("50%%%(title).120s.%(ext)s"));
        assert_eq!(at("--audio-quality").as_deref(), Some("128K"));
        assert_eq!(at("--merge-output-format").as_deref(), Some("mp4"));
        assert_eq!(args[args.len() - 2..], ["--", "https://www.youtube.com/watch?v=abc"]);

        let compressed = text(&Quality { compress: true, ..audio });
        assert!(!compressed.iter().any(|a| a == "-x"));
    }

    #[test]
    fn error_text_keeps_the_last_error_and_the_tip() {
        let stderr = "\x1b[0;31mWARNING: old\x1b[0m\nERROR: [youtube] abc: Video unavailable\n";
        assert_eq!(clean_err(Path::new("yt-dlp"), stderr), format!("[youtube] abc: Video unavailable\n{YT_TIP}"));
        assert_eq!(clean_err(Path::new("yt-dlp"), ""), format!("yt-dlp {SILENT}"));
    }

    #[test]
    fn meter_reports_stages_and_ticks() {
        let rec = Recorder::default();
        let mut meter = Meter { progress: &rec, last_done: None, processing: false, file: None };
        for line in ["RC 50 100 NA", "RC 100 100 NA", "RC 10 NA 400", "PP", "PP", "FILE /x/a b.mp4"] {
            meter.line(line);
        }
        assert_eq!(rec.stages.borrow().as_slice(), ["downloading", "downloading", "processing"]);
        assert_eq!(rec.ticks.borrow().as_slice(), [0.5, 1.0, 0.025, 0.99]);
        assert_eq!(meter.file.as_deref(), Some("/x/a b.mp4"));
    }

    #[derive(Default)]
    struct Recorder {
        stages: RefCell<Vec<String>>,
        ticks: RefCell<Vec<f64>>,
    }

    impl Progress for Recorder {
        fn stage(&self, text: &str) {
            self.stages.borrow_mut().push(text.to_string());
        }
        fn tick(&self, frac: f64) {
            self.ticks.borrow_mut().push(frac);
        }
    }

    // ── fake yt-dlp programs, run for real (Unix only) ──

    #[cfg(unix)]
    mod fake {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        /// Writes a shell script into `dir`. It also writes its arguments, one per line, to `<name>.args` next to it.
        pub fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
            let path = dir.join(name);
            let text = format!("#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$(dirname \"$0\")/{name}.args\"\n{body}\n");
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        pub fn args_of(dir: &Path, name: &str) -> Option<String> {
            std::fs::read_to_string(dir.join(format!("{name}.args"))).ok()
        }

        /// Looks programs up only in `dir`, so the tests don't depend on PATH.
        pub fn lookup_in(dir: PathBuf) -> impl Fn(&str) -> Vec<PathBuf> {
            move |name: &str| {
                let p = dir.join(name);
                p.is_file().then_some(p).into_iter().collect()
            }
        }

        /// Reads -P, prints the progress lines and the file name, and writes the file.
        pub const WRITES_VIDEO: &str = r#"dest=
while [ $# -gt 0 ]; do
  if [ "$1" = -P ]; then dest=$2; fi
  shift
done
printf 'RC 50 100 NA\nRC 100 100 NA\nPP\nFILE %s\n' "$dest/video.mp4"
: > "$dest/video.mp4""#;
    }

    #[cfg(unix)]
    fn quality() -> Quality {
        Quality { audio_only: false, height: 0, abr: 0, compress: false }
    }

    #[cfg(unix)]
    #[test]
    fn download_uses_yt_dlp_rs_first_and_reports_progress() {
        let dir = tempfile::tempdir().unwrap();
        fake::script(dir.path(), "yt-dlp-rs", fake::WRITES_VIDEO);
        fake::script(dir.path(), "yt-dlp", "exit 1");
        let rec = Recorder::default();
        let lookup = fake::lookup_in(dir.path().to_path_buf());
        let path = download_with(&lookup, "https://www.youtube.com/watch?v=abc", dir.path(), "50%", &quality(), &rec)
            .expect("download should work");
        assert!(path.is_file() && path.ends_with("video.mp4"));
        assert_eq!(rec.stages.borrow().as_slice(), ["downloading", "processing"]);
        assert_eq!(rec.ticks.borrow().as_slice(), [0.5, 1.0, 0.99]);
        let args = fake::args_of(dir.path(), "yt-dlp-rs").unwrap();
        assert!(args.starts_with("--ignore-config\n--no-warnings\n--color\nnever\n"));
        assert!(args.contains("\n--no-playlist\n") && args.contains("\n--newline\n") && args.contains("\n--no-quiet\n"));
        assert!(args.ends_with("\n--\nhttps://www.youtube.com/watch?v=abc\n"));
        assert!(fake::args_of(dir.path(), "yt-dlp").is_none(), "the second program must not run when the first works");
    }

    #[cfg(unix)]
    #[test]
    fn download_falls_back_to_yt_dlp_once() {
        let dir = tempfile::tempdir().unwrap();
        fake::script(dir.path(), "yt-dlp-rs", "echo 'ERROR: broken' >&2\nexit 1");
        fake::script(dir.path(), "yt-dlp", fake::WRITES_VIDEO);
        let rec = Recorder::default();
        let lookup = fake::lookup_in(dir.path().to_path_buf());
        let out = download_with(&lookup, "u", dir.path(), "", &quality(), &rec);
        assert!(out.is_ok(), "{out:?}");
        assert!(fake::args_of(dir.path(), "yt-dlp-rs").is_some() && fake::args_of(dir.path(), "yt-dlp").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_copy_first_in_path_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let (dead, live) = (dir.path().join("dead"), dir.path().join("live"));
        std::fs::create_dir(&dead).unwrap();
        std::fs::create_dir(&live).unwrap();
        fake::script(&dead, "yt-dlp", "exit 1");
        fake::script(&live, "yt-dlp", "echo '{\"title\": \"Clip\"}'");
        let both = |name: &str| [&dead, &live].iter().map(|d| d.join(name)).filter(|p| p.is_file()).collect::<Vec<_>>();
        assert_eq!(fetch_info_with(&both, "u", false).unwrap()["title"], "Clip");
        // what the working copy says counts, in any order
        fake::script(&live, "yt-dlp", "echo 'ERROR: Video unavailable' >&2\nexit 1");
        let reversed = |name: &str| both(name).into_iter().rev().collect::<Vec<_>>();
        for error in [fetch_info_with(&both, "u", false), fetch_info_with(&reversed, "u", false)] {
            assert_eq!(error.unwrap_err(), Error::Other(format!("Video unavailable\n{YT_TIP}")));
        }
        let error = fetch_info_with(&fake::lookup_in(dead.clone()), "u", false).unwrap_err().to_string();
        assert!(error.contains(&*dead.join("yt-dlp").to_string_lossy()) && error.contains(SILENT), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn download_error_when_both_fail() {
        let dir = tempfile::tempdir().unwrap();
        fake::script(dir.path(), "yt-dlp-rs", "echo 'ERROR: boom' >&2\nexit 1");
        fake::script(dir.path(), "yt-dlp", "echo 'WARNING: x' >&2\necho 'ERROR: [youtube] abc: Video unavailable' >&2\nexit 1");
        let rec = Recorder::default();
        let lookup = fake::lookup_in(dir.path().to_path_buf());
        let err = download_with(&lookup, "u", dir.path(), "", &quality(), &rec).unwrap_err();
        assert_eq!(err, Error::Other(format!("[youtube] abc: Video unavailable\n{YT_TIP}")));
        assert!(fake::args_of(dir.path(), "yt-dlp-rs").is_some() && fake::args_of(dir.path(), "yt-dlp").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn only_one_program_is_tried_when_it_is_the_only_one() {
        let dir = tempfile::tempdir().unwrap();
        fake::script(dir.path(), "yt-dlp", "echo 'ERROR: nope' >&2\nexit 1");
        let rec = Recorder::default();
        let lookup = fake::lookup_in(dir.path().to_path_buf());
        let err = download_with(&lookup, "u", dir.path(), "", &quality(), &rec).unwrap_err();
        assert!(matches!(err, Error::Other(ref m) if m.starts_with("nope\n")), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn no_program_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let rec = Recorder::default();
        let lookup = fake::lookup_in(dir.path().to_path_buf());
        let err = download_with(&lookup, "u", dir.path(), "", &quality(), &rec).unwrap_err();
        assert_eq!(err, Error::Other(NOT_INSTALLED.into()));
        assert!(ytdlp_programs(&lookup).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn download_without_a_file_says_so() {
        let dir = tempfile::tempdir().unwrap();
        fake::script(dir.path(), "yt-dlp-rs", "echo 'RC 1 2 NA'");
        let rec = Recorder::default();
        let lookup = fake::lookup_in(dir.path().to_path_buf());
        let err = download_with(&lookup, "u", dir.path(), "", &quality(), &rec).unwrap_err();
        assert_eq!(err, Error::Other("Download finished but the file wasn't found".into()));
    }

    #[cfg(unix)]
    #[test]
    fn info_is_parsed_from_json() {
        let dir = tempfile::tempdir().unwrap();
        fake::script(dir.path(), "yt-dlp-rs", r#"printf '%s' '{"title":"Clip","duration":12,"formats":[{"vcodec":"avc1","width":1280,"height":720}]}'"#);
        let lookup = fake::lookup_in(dir.path().to_path_buf());
        let info = fetch_info_with(&lookup, "u", false).unwrap();
        assert_eq!(info["title"], "Clip");
        let args = fake::args_of(dir.path(), "yt-dlp-rs").unwrap();
        assert!(args.contains("\n-J\n") && args.contains("\n--no-playlist\n"));
    }
}
