//! Looking at files: ffprobe, what kind of media something is, and finding media in folders.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as Atomic};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::args;
use crate::common::{cpu_count, ext_of, file_size, fmt_bytes, fmt_duration, fmt_rate, short_number};
use crate::ffmpeg::{capture, NULL_DEVICE};
use crate::types::{fail, Error, Kind, Rate, Result, Trim};

/// What ffprobe says about a file, as it is: {"streams": [...], "format": {...}}
pub type Info = Value;

// bulk folder scan (.ts is left out on purpose, it matches TypeScript files)
const VIDEO_EXTS: &[&str] = &[".mts", ".m2ts", ".m2t", ".mp4", ".m4v", ".mov", ".mkv", ".avi", ".mpg", ".mpeg", ".wmv", ".webm",
                              ".3gp", ".flv", ".mxf"];
const IMAGE_EXTS: &[&str] = &[".png", ".jpg", ".jpeg", ".webp", ".avif", ".bmp", ".tif", ".tiff"];
const AUDIO_EXTS: &[&str] = &[".mp3", ".m4a", ".aac", ".ogg", ".oga", ".opus", ".flac", ".wav", ".wma", ".aiff", ".aif", ".ac3"];

pub const UNREADABLE: &str = "Can't read this file (corrupt or not media)";

pub fn get_media_info(path: &Path) -> Result<Info> {
    let args = args!["-v", "error", "-print_format", "json", "-show_format", "-show_streams", path];
    let r = capture("ffprobe", &args, Duration::from_secs(300))?;
    if !r.ok {
        return fail(UNREADABLE);
    }
    serde_json::from_str(&r.stdout).map_err(|_| Error::Other(UNREADABLE.into()))
}

/// Do `work` for all items on several threads. The results are in the order of the items.
pub fn in_parallel<T: Sync, R: Send>(items: &[T], threads: usize, work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|s| {
        for _ in 0..threads.min(items.len()) {
            s.spawn(|| {
                while let Some((i, item)) = { let i = next.fetch_add(1, Atomic::SeqCst); items.get(i).map(|x| (i, x)) } {
                    let r = work(item);
                    done.lock().unwrap().push((i, r));
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, r)| r).collect()
}

/// `get_media_info` for many files, several at once. None for the ones ffprobe can't read.
pub fn probe_files(files: &[PathBuf]) -> Vec<Option<Info>> {
    in_parallel(files, cpu_count().min(8), |f| get_media_info(f).ok())
}

// ── reading ffprobe's answer: numbers can be numbers or text in it ──

pub fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

pub fn number(v: &Value, key: &str) -> Option<f64> {
    match &v[key] {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok().filter(|x: &f64| x.is_finite()),
        _ => None,
    }
}

pub fn int(v: &Value, key: &str) -> Option<i64> {
    match &v[key] {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// All streams of a type: "video", "audio" or "subtitle".
pub fn streams<'a>(info: &'a Info, kind: &str) -> Vec<&'a Value> {
    info["streams"].as_array().map(|all| all.iter().filter(|s| text(s, "codec_type") == kind).collect()).unwrap_or_default()
}

/// The picture, but not the cover art of a song.
pub fn video_stream(info: &Info) -> Option<&Value> {
    streams(info, "video").into_iter().find(|s| s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0)
}

pub fn audio_stream(info: &Info) -> Option<&Value> {
    streams(info, "audio").into_iter().next()
}

/// (width, height) of a video stream as stored in the file.
pub fn size_of(v: &Value) -> (u32, u32) {
    let get = |key, default| int(v, key).filter(|n| *n > 0).map_or(default, |n| n as u32);
    (get("width", 1920), get("height", 1080))
}

/// None if there is nothing to see or hear in it.
pub fn detect_type(info: &Info) -> Option<Kind> {
    let (v, a) = (video_stream(info), audio_stream(info));
    let Some(v) = v else { return a.map(|_| Kind::Audio) };       // mp3/m4a with cover art stays audio
    if a.is_some() {
        return Some(Kind::Video);
    }
    let frames = int(v, "nb_frames");
    let name = text(&info["format"], "format_name");
    let short = number(&info["format"], "duration").unwrap_or(0.0) < 0.2;
    if frames == Some(1) || name.contains("_pipe") || name == "image2" || frames.is_none() && short {
        return Some(Kind::Image);
    }
    Some(Kind::Video)                       // animated gif / silent clip: treated as video
}

pub fn get_duration(info: &Info) -> Result<f64> {
    let all = info["streams"].as_array().map(Vec::as_slice).unwrap_or_default();
    std::iter::once(&info["format"]).chain(all).filter_map(|x| number(x, "duration")).find(|d| *d != 0.0).filter(|d| *d > 0.0)
        .ok_or_else(|| Error::Other("Could not read the duration of this file".into()))
}

/// Exact source frame rate (e.g. 30000/1001), 30 if ffprobe gives nothing sane.
pub fn get_fps(v: &Value) -> Rate {
    for key in ["avg_frame_rate", "r_frame_rate"] {
        if let Some((n, d)) = text(v, key).split_once('/') {
            if let (Ok(n), Ok(d)) = (n.parse(), d.parse()) {
                if let Some(rate) = Rate::new(n, d).filter(|r| *r <= Rate::whole(240)) {
                    return rate;
                }
            }
        }
    }
    Rate::whole(30)
}

/// What a file is going by its extension.
pub fn file_kind(path: &Path) -> Option<Kind> {
    let ext = ext_of(path);
    let is = |list: &[&str]| list.contains(&ext.as_str());
    if is(VIDEO_EXTS) { Some(Kind::Video) } else if is(IMAGE_EXTS) { Some(Kind::Image) } else if is(AUDIO_EXTS) { Some(Kind::Audio) } else { None }
}

/// Order that puts clip2 before clip10.
pub fn natural_cmp(a: &Path, b: &Path) -> Ordering {
    fn parts(p: &Path) -> Vec<(Option<u128>, String)> {
        let (mut out, mut digits): (Vec<(Option<u128>, String)>, bool) = (vec![(None, String::new())], false);
        for c in p.to_string_lossy().to_lowercase().chars() {
            if c.is_ascii_digit() != digits {
                digits = !digits;
                out.push((None, String::new()));
            }
            out.last_mut().unwrap().1.push(c);
        }
        out.iter_mut().for_each(|x| x.0 = x.1.parse().ok());
        out
    }
    parts(a).cmp(&parts(b)).then_with(|| a.cmp(b))
}

/// All media files under `folder` by kind, only the kinds that were found, in natural order, ignoring our output folder.
pub fn collect_media(folder: &Path, skip: &Path) -> Vec<(Kind, Vec<PathBuf>)> {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let (skip, root) = (real(skip), real(folder));
    // ratecap's own results are only ignored when scanning a folder that CONTAINS the output folder, a folder inside it
    // (for example output/youtube/My Mix) is a normal input
    let ignore_output = !root.starts_with(&skip);
    let mut found = Kind::ALL.map(|k| (k, Vec::new()));
    let mut todo = vec![folder.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with(".tmp_") {
                continue;
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if !(ignore_output && real(&path) == skip) {
                    todo.push(path);
                }
            } else if let Some(kind) = file_kind(&path).filter(|_| path.is_file()) {
                found.iter_mut().filter(|(k, _)| *k == kind).for_each(|(_, files)| files.push(path.clone()));
            }
        }
    }
    found.iter_mut().for_each(|(_, files)| files.sort_by(|a, b| natural_cmp(a, b)));
    found.into_iter().filter(|(_, files)| !files.is_empty()).collect()
}

fn field_order(v: &Value) -> Option<bool> {
    match text(v, "field_order") {
        "tt" | "bb" | "tb" | "bt" => Some(true),
        "progressive" => Some(false),
        _ => None,
    }
}

/// Camcorder footage (AVCHD .MTS) is usually interlaced, which looks combed if re-encoded as is.
pub fn is_interlaced(path: &Path, v: &Value) -> bool {
    static FOUND: OnceLock<Regex> = OnceLock::new();
    if let Some(known) = field_order(v) {
        return known;
    }
    // ffprobe doesn't always know for transport streams, so look at the first frames
    let args = args!["-hide_banner", "-nostdin", "-v", "info", "-i", path, "-map", "0:v:0", "-vf", "idet", "-frames:v", "150",
                     "-an", "-f", "null", NULL_DEVICE];
    let Ok(r) = capture("ffmpeg", &args, Duration::from_secs(60)) else { return false };
    let re = FOUND.get_or_init(|| {
        Regex::new(r"Multi frame detection:\s*TFF:\s*([0-9]+)\s*BFF:\s*([0-9]+)\s*Progressive:\s*([0-9]+)").unwrap()
    });
    // ffmpeg prints the idet stats twice (an empty warm-up block first), the last one is the real result
    let Some(m) = re.captures_iter(&r.stderr).last() else { return false };
    let n = |i: usize| m[i].parse::<u64>().unwrap_or(0);
    n(1) + n(2) > 3 * n(3)                  // clearly interlaced, not just a few ambiguous frames
}

/// Pixel aspect ratio of an anamorphic clip (1440x1080 AVCHD is 4:3), 1.0 for normal square pixels.
pub fn sar_factor(v: &Value) -> f64 {
    let f = text(v, "sample_aspect_ratio").split_once(':').and_then(|(n, d)| Some(n.parse::<f64>().ok()? / d.parse::<f64>().ok()?));
    f.filter(|f| f.is_finite() && *f > 0.0 && (f - 1.0).abs() > 0.01).unwrap_or(1.0)
}

/// "HDR10", "HLG" or None for normal color.
pub fn hdr_name(v: &Value) -> Option<&'static str> {
    match text(v, "color_transfer") {
        "smpte2084" => Some("HDR10"),
        "arib-std-b67" => Some("HLG"),
        _ => None,
    }
}

/// Where a picture keeps its transparency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alpha {
    Inside,
    /// as a second picture (AVIF)
    Separate,
}

/// None if a picture has no transparency, also when it could have some but every pixel is solid, as in most screenshots.
pub fn alpha_plane(path: &Path, info: &Info) -> Option<Alpha> {
    let pictures = streams(info, "video");
    let fmt = pictures.first().map_or("", |s| text(s, "pix_fmt"));
    let second = pictures.len() == 2 && ext_of(path) == ".avif" && text(pictures[1], "pix_fmt").starts_with("gray")
        && size_of(pictures[0]) == size_of(pictures[1]);
    let has_alpha = fmt == "pal8" || fmt.starts_with("ya") || ["rgba", "bgra", "argb", "abgr", "yuva", "gbrap"].iter().any(|x| fmt.contains(x));
    let (place, map, filter) = if second {
        (Alpha::Separate, "0:v:1", "format=gray")
    } else if has_alpha {
        (Alpha::Inside, "0:v:0", "format=rgba,alphaextract")
    } else {
        return None;
    };
    let filter = format!("{filter},signalstats,metadata=print:key=lavfi.signalstats.YMIN:file=-");
    let args = args!["-hide_banner", "-nostdin", "-v", "error", "-i", path, "-map", map, "-vf", filter, "-frames:v", "1",
                     "-f", "null", NULL_DEVICE];
    let out = capture("ffmpeg", &args, Duration::from_secs(60)).map(|r| r.stdout).unwrap_or_default();
    let lowest = out.split("YMIN=").nth(1).and_then(|x| x.split(|c: char| !c.is_ascii_digit()).next()?.parse::<u32>().ok());
    if lowest == Some(255) { None } else { Some(place) }
}

/// How many bytes of the file belong to this stretch of it (reads the packet sizes, decodes nothing).
pub fn range_bytes(path: &Path, trim: Trim) -> Option<u64> {
    let args = args!["-v", "error", "-show_entries", "packet=size", "-of", "csv=p=0", "-read_intervals",
                     format!("{:.3}%+{:.3}", trim.start, trim.length), path];
    let out = capture("ffprobe", &args, Duration::from_secs(120)).ok()?.stdout;
    let sum = out.lines().filter_map(|l| l.split(|c: char| !c.is_ascii_digit()).next()?.parse::<u64>().ok()).sum();
    (sum > 0).then_some(sum)
}

/// Compact technical summary of a file: (label, text) for Video / Audio / Image / File.
pub fn media_lines(info: &Info, path: &Path, kind: Kind) -> Vec<(&'static str, String)> {
    let fmt = &info["format"];
    let size = file_size(path);
    let dur = number(fmt, "duration").filter(|d| *d > 0.0);
    let total = number(fmt, "bit_rate").filter(|b| *b > 0.0).or(dur.map(|d| size as f64 * 8.0 / d));
    let audios = streams(info, "audio");
    let sound_bps: f64 = audios.iter().filter_map(|a| number(a, "bit_rate")).sum();
    let codec = |s: &Value| s["codec_name"].as_str().unwrap_or("?").to_string();
    let join = |bits: Vec<String>| bits.into_iter().filter(|b| !b.is_empty()).collect::<Vec<_>>().join(", ");
    let mut rows = Vec::new();
    if let Some(v) = video_stream(info) {
        let (w, h) = size_of(v);
        let mut bits = vec![codec(v), format!("{w}x{h}")];
        if kind == Kind::Image {
            bits.push(text(v, "pix_fmt").into());
            rows.push(("Image", join(bits)));
        } else {
            if !text(v, "profile").is_empty() {
                bits[0] += &format!(" {}", text(v, "profile"));
            }
            let scan = match field_order(v) { Some(true) => " interlaced", Some(false) => " progressive", None => "" };
            bits.push(format!("{} fps{scan}", short_number(get_fps(v).f64(), 3)));
            bits.push(text(v, "pix_fmt").into());
            bits.push(hdr_name(v).unwrap_or("").into());
            match (number(v, "bit_rate").filter(|b| *b > 0.0), total) {
                (Some(b), _) => bits.push(fmt_rate(b)),
                // many containers (MPEG-TS) don't state it, so estimate from the total
                (None, Some(t)) if t > sound_bps => bits.push(format!("~{}", fmt_rate(t - sound_bps))),
                _ => {}
            }
            rows.push(("Video", join(bits)));
        }
    }
    if let Some(a) = audios.first() {
        let layout = match int(a, "channels") {
            Some(1) => "mono".into(),
            Some(2) => "stereo".into(),
            Some(6) => "5.1".into(),
            Some(8) => "7.1".into(),
            Some(n @ 1..) => format!("{n}ch"),
            _ => String::new(),
        };
        let rate = number(a, "sample_rate").map(|r| format!("{} kHz", short_number(r / 1000.0, 3))).unwrap_or_default();
        let more = if audios.len() > 1 { format!("  (+{} more)", audios.len() - 1) } else { String::new() };
        rows.push(("Audio", join(vec![codec(a), layout, rate, number(a, "bit_rate").map(fmt_rate).unwrap_or_default()]) + &more));
    }
    let mut parts = vec![ext_of(path).trim_start_matches('.').to_uppercase(), fmt_bytes(size)];
    if text(fmt, "format_name").contains("mpegts") {
        parts[0] += " (MPEG-TS)";
    }
    if kind != Kind::Image {
        parts.push(dur.map(fmt_duration).unwrap_or_default());
        parts.push(total.map(fmt_rate).unwrap_or_default());
    }
    rows.push(("File", join(parts)));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kinds() {
        let video = |frames: &str| json!({"codec_type": "video", "nb_frames": frames});
        let audio = json!({"codec_type": "audio"});
        let cover = json!({"codec_type": "video", "disposition": {"attached_pic": 1}});
        let kind = |streams: Value, name: &str| detect_type(&json!({"streams": streams, "format": {"format_name": name, "duration": "9"}}));
        assert_eq!(kind(json!([audio, cover]), "mp3"), Some(Kind::Audio));
        assert_eq!(kind(json!([video("90"), audio]), "mov"), Some(Kind::Video));
        assert_eq!(kind(json!([video("90")]), "gif"), Some(Kind::Video));
        assert_eq!(kind(json!([video("1")]), "mov"), Some(Kind::Image));
        assert_eq!(kind(json!([video("90")]), "png_pipe"), Some(Kind::Image));
        assert_eq!(kind(json!([]), "x"), None);
    }

    #[test]
    fn numbers_in_names_sort_like_numbers() {
        let mut names = ["clip10.mp4", "Clip2.mp4", "clip1.mp4", "a.mp4"].map(PathBuf::from);
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["a.mp4", "clip1.mp4", "Clip2.mp4", "clip10.mp4"].map(PathBuf::from));
    }

    #[test]
    fn frame_rates() {
        assert_eq!(get_fps(&json!({"avg_frame_rate": "30000/1001"})), Rate::new(30000, 1001).unwrap());
        assert_eq!(get_fps(&json!({"avg_frame_rate": "0/0", "r_frame_rate": "25/1"})), Rate::whole(25));
        assert_eq!(get_fps(&json!({"avg_frame_rate": "90000/1"})), Rate::whole(30));
    }

    #[test]
    fn the_output_folder_is_not_scanned() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("output");
        std::fs::create_dir_all(out.join("mix")).unwrap();
        for f in ["a.mp4", "b.JPG", "c.ts", "output/x.mp4", "output/mix/y.mp4"] {
            std::fs::write(dir.path().join(f), "").unwrap();
        }
        let count = |folder: &Path| collect_media(folder, &out).iter().map(|(k, f)| (*k, f.len())).collect::<Vec<_>>();
        assert_eq!(count(dir.path()), [(Kind::Video, 1), (Kind::Image, 1)]);
        assert_eq!(count(&out.join("mix")), [(Kind::Video, 1)]);
    }
}
