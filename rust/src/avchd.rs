//! Sony Handycam (AVCHD) footage: read the recording date from the clip and burn it into the picture.
//!
//! A Handycam stores the recording time twice inside every .MTS clip:
//!   1. as a picture-subtitle track (the exact "Data Code" graphic the camera shows)
//!   2. as MDPM metadata in the H.264 stream (a real date and time every ~0.5 s)
//! The CPI/MPL files next to the clip are not needed for the date.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, Timelike};
use serde_json::Value;

use crate::args;
use crate::common::{copy_file_date, ext_of, name_of, save_config, Config};
use crate::console::{self, escape, kv};
use crate::convert::{audio_codecs, creation_meta, place, plan_audio, temp_in, AudioMode, Container};
use crate::ffmpeg::{run_ffmpeg, Args};
use crate::media::{get_duration, int, is_interlaced, number, sar_factor, text, video_stream, Info};
use crate::progress::Lane;
use crate::prompts::{choice, confirm, select, select_back};
use crate::types::{fail, Burn, Result};

const MDPM_UUID: [u8; 16] =
    [0x17, 0xee, 0x8c, 0x60, 0xf8, 0x4d, 0x11, 0xd9, 0x8c, 0xd6, 0x08, 0x00, 0x20, 0x0c, 0x9a, 0x66];

// Handycam on-screen Data Code, measured from a capture of the camera's own playback (fractions of the frame):
// two right-aligned lines (date over time), medium-weight white digits with a thin black outline, no background box.
// The camera spaces its characters differently from a normal font, so each group (day, month, year, hours,
// minutes, seconds) is placed on its own at the position measured from that capture.
const DC_SIZE: f64 = 0.0702;        // font size / frame height (Arial Regular digits are 0.716 of this)
const DC_RIGHT: f64 = 0.917;        // right edge of the digits / frame width
const DC_DATE_TOP: f64 = 0.7009;    // top of the date digits / frame height
const DC_TIME_TOP: f64 = 0.7824;    // top of the time digits / frame height
const DC_BEARING: f64 = 0.05;       // a glyph's right side bearing in font sizes (turns an ink edge into a text origin)
const DC_DASH_DROP: f64 = 0.0298;   // a lone hyphen is placed by its own top edge, so it is dropped to where the camera draws it
// right ink edge of each group, as a fraction of the frame height, counted left from the right edge of the text
const DC_X_YEAR: f64 = 0.0;
const DC_X_DASH2: f64 = -0.1616;
const DC_X_MONTH: f64 = -0.1871;
const DC_X_DASH1: f64 = -0.2700;
const DC_X_DAY: f64 = -0.2962;
const DC_X_SEC: f64 = 0.0;
const DC_X_MIN: f64 = -0.0928;
const DC_X_HOUR: f64 = -0.1885;

pub const BURN_QUALITY: &[(&str, u32)] = &[
    ("High quality (looks identical to the original, recommended)", 18),
    ("Very high quality (bigger files)", 14),
    ("Lossless (huge files, some players can't open them)", 0),
];
pub const BURN_SPEEDS: &[(&str, &str)] = &[("Fast", "veryfast"), ("Balanced", "medium"), ("Slow (smaller file)", "slow")];

/// What the camera left in a clip.
#[derive(Debug, Clone, Default)]
pub struct Clip {
    pub first: Option<NaiveDateTime>,
    pub offset: Option<f64>,
    pub model: String,
    pub duration: f64,
}
#[derive(Debug, Clone)]
pub struct BurnQuality { pub crf: u32, pub preset: String, pub audio: AudioMode }

pub fn is_mts(path: &Path) -> bool {
    matches!(ext_of(path).as_str(), ".mts" | ".m2ts")
}

/// The STREAM folder of an AVCHD recording (a card or a copy of it), or None.
pub fn find_avchd_stream(path: &Path) -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = ["PRIVATE/AVCHD/BDMV/STREAM", "AVCHD/BDMV/STREAM", "BDMV/STREAM", "STREAM"]
        .iter().map(|rel| rel.split('/').fold(path.to_path_buf(), |p, part| p.join(part))).collect();
    if path.file_name().is_some_and(|n| n.to_string_lossy().to_uppercase() == "STREAM") {
        cands.push(path.to_path_buf());
    }
    cands.into_iter().find(|d| std::fs::read_dir(d).is_ok_and(|all| all.flatten().any(|p| is_mts(&p.path()))))
}

fn bcd(b: u8) -> u32 {
    (b >> 4) as u32 * 10 + (b & 15) as u32
}

/// Decode Sony's MDPM block (what follows the SEI UUID). Returns (date and time, camera model) or None.
fn parse_mdpm(data: &[u8]) -> Option<(NaiveDateTime, String)> {
    if !data.starts_with(b"MDPM") {
        return None;
    }
    let mut tags: HashMap<u8, &[u8]> = HashMap::new();
    for k in 0..data.get(4).copied().unwrap_or(0) as usize {
        let Some(e) = data.get(5 + 5 * k..10 + 5 * k) else { break };
        tags.insert(e[0], &e[1..]);
    }
    let (t18, t19) = (tags.get(&0x18)?, tags.get(&0x19)?);     // 0x18 = zone/year/month, 0x19 = day/hour/minute/second (BCD)
    let year = (bcd(t18[1]) * 100 + bcd(t18[2])) as i32;
    if !(1..=9999).contains(&year) {
        return None;
    }
    let dt = NaiveDate::from_ymd_opt(year, bcd(t18[3]), bcd(t19[0]))?.and_hms_opt(bcd(t19[1]), bcd(t19[2]), bcd(t19[3]))?;
    let mut model: Vec<u8> = [0xE4, 0xE5, 0xE6].iter().filter_map(|t| tags.get(t)).flat_map(|v| v.iter().copied()).collect();
    while model.last() == Some(&0) {
        model.pop();
    }
    let model = model.iter().map(|&b| if b.is_ascii() { b as char } else { '\u{FFFD}' }).collect();
    Some((dt, model))
}

fn pes_pts(b: &[u8]) -> u64 {
    let b: [u64; 5] = std::array::from_fn(|i| b[i] as u64);
    (((b[0] >> 1) & 7) << 30) | (b[1] << 22) | ((b[2] >> 1) << 15) | (b[3] << 7) | (b[4] >> 1)
}

/// Fill `buf` as far as the file goes.
fn read_full(f: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

/// Calls `found(pts, first `want` or so bytes)` for every timestamped picture in one PID of a transport stream (188 and
/// 192 byte packets), until it returns false. Only the packets at the start of a picture are looked at one by one, the
/// rest is skipped.
fn picture_starts(f: &mut (impl Read + Seek), pid: u32, want: usize,
                  mut found: impl FnMut(u64, &[u8]) -> bool) -> std::io::Result<()> {
    let mut head = [0u8; 400];
    let got = read_full(f, &mut head)?;
    f.rewind()?;
    let size = if got > 196 && head[4] == b'G' && head[196] == b'G' { 192 } else { 188 };
    let skip = size - 188;
    // the second header byte of a packet that starts a picture, with the high PID bits
    let start = 0x40 | (pid >> 8);
    let mut pts: Option<u64> = None;            // None while there is no picture to collect
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; size * 2048];
    loop {
        let n = read_full(f, &mut chunk)? / size;
        if n == 0 {
            break;
        }
        let mut k = 0;
        while k < n {
            if pts.is_none() {
                let next = chunk[k * size..n * size].chunks_exact(size).position(|p| (p[skip + 1] & 0x5F) as u32 == start);
                let Some(next) = next else { break };
                k += next;
            }
            let p = &chunk[k * size + skip..(k + 1) * size];
            k += 1;
            if p[0] != 0x47 || ((((p[1] & 0x1F) as u32) << 8) | p[2] as u32) != pid || p[3] & 0x10 == 0 {
                continue;
            }
            let from = if p[3] & 0x20 != 0 { 5 + p[4] as usize } else { 4 };
            let mut payload = p.get(from..).unwrap_or_default();
            if p[1] & 0x40 != 0 {
                if let Some(t) = pts {
                    if !found(t, &buf) {
                        return Ok(());
                    }
                }
                pts = None;
                buf.clear();
                if payload.len() < 15 || !payload.starts_with(&[0, 0, 1]) || payload[7] & 0x80 == 0 {
                    continue;
                }
                pts = Some(pes_pts(&payload[9..14]));
                payload = payload.get(9 + payload[8] as usize..).unwrap_or_default();
            }
            buf.extend_from_slice(payload);
            if buf.len() >= want {
                if let Some(t) = pts.take() {
                    if !found(t, &buf) {
                        return Ok(());
                    }
                }
            }
        }
    }
    if let Some(t) = pts {
        found(t, &buf);
    }
    Ok(())
}

/// First few MDPM stamps as ([(seconds from the start of the file, date and time)], camera model).
fn read_mdpm(path: &Path, pid: u32, start_time: f64) -> std::io::Result<(Vec<(f64, NaiveDateTime)>, String)> {
    const MAX_HITS: usize = 12;
    let (mut samples, mut model) = (Vec::new(), String::new());
    // the stamp sits in the first bytes of each picture
    picture_starts(&mut File::open(path)?, pid, 1024, |pts, buf| {
        let at = buf.windows(16).position(|w| w == MDPM_UUID);
        let stamp = at.and_then(|i| parse_mdpm(&buf[i + 16..buf.len().min(i + 216)]));
        if let Some((dt, name)) = stamp {
            samples.push((pts as f64 / 90000.0 - start_time, dt));
            if model.is_empty() {
                model = name;
            }
        }
        samples.len() < MAX_HITS
    })?;
    Ok((samples, model))
}

/// Each stamp says "the clock showed S during this frame", so the clock's phase must fit all of them.
fn fit_offset(samples: &[(f64, NaiveDateTime)]) -> Option<f64> {
    let pairs = || samples.iter().map(|(p, dt)| (*p, dt.and_utc().timestamp() as f64));
    let lo = pairs().map(|(p, s)| s - p).reduce(f64::max)?;
    let hi = pairs().map(|(p, s)| s + 1.0 - p).reduce(f64::min)?;
    Some(if lo < hi { (lo + hi) / 2.0 } else { lo })
}

/// A stream id like "0x1011".
fn stream_id(v: &Value) -> Option<u32> {
    match &v["id"] {
        Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
        Value::String(s) => match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => s.trim().parse().ok(),
        },
        _ => None,
    }
}

/// The recording date of a clip, read from the Sony MDPM stamps inside its video stream.
pub fn inspect_clip(path: &Path, info: &Info) -> Clip {
    let format = &info["format"];
    let mut out = Clip { duration: number(format, "duration").unwrap_or(0.0), ..Clip::default() };
    let pid = video_stream(info).and_then(stream_id).filter(|p| *p > 0);
    let Some(pid) = pid.filter(|_| text(format, "format_name").contains("mpegts")) else { return out };
    let Ok((samples, model)) = read_mdpm(path, pid, number(format, "start_time").unwrap_or(0.0)) else { return out };
    out.model = model;
    out.first = samples.first().map(|s| s.1);
    out.offset = fit_offset(&samples);
    out
}

fn find_font() -> Option<PathBuf> {
    let (names, bases): (&[&str], Vec<PathBuf>) = if cfg!(windows) {
        let windows = std::env::var_os("WINDIR").map_or_else(|| PathBuf::from("C:/Windows"), PathBuf::from);
        (&["arial.ttf", "segoeui.ttf", "tahoma.ttf", "verdana.ttf", "arialbd.ttf"], vec![windows.join("Fonts")])
    } else {
        (&["LiberationSans-Regular.ttf", "Arial.ttf", "Arial Unicode.ttf", "DejaVuSans.ttf", "Helvetica.ttc"],
         ["/usr/share/fonts/truetype/dejavu", "/usr/share/fonts/TTF", "/usr/share/fonts/truetype/liberation",
          "/Library/Fonts", "/System/Library/Fonts/Supplemental", "/System/Library/Fonts"].map(PathBuf::from).to_vec())
    };
    // the preferred font wins, whichever folder it is in
    names.iter().flat_map(|n| bases.iter().map(move |b| b.join(n))).find(|p| p.is_file())
}

/// The calendar date for each stretch of the clip, split where midnight passes: [(from s, to s or None, date)].
fn date_segments(offset: f64, duration: f64) -> Vec<(f64, Option<f64>, NaiveDate)> {
    const DAY: i64 = 86_400;
    let (mut t, mut out) = (0.0, Vec::new());
    loop {
        // to the microsecond, so that a time a hair before midnight counts as the new day
        let micros = ((offset + t) * 1e6).round_ties_even() as i64;
        let day = micros.div_euclid(DAY * 1_000_000);
        let Some(date) = DateTime::from_timestamp(day * DAY, 0).map(|d| d.date_naive()) else { return out };
        let midnight = ((day + 1) * DAY) as f64 - offset;
        if midnight > duration + 1.0 {
            out.push((t, None, date));
            return out;
        }
        out.push((t, Some(midnight), date));
        t = midnight;
    }
}

/// Draw the Handycam Data Code: date over time, right aligned, white digits with a thin black outline.
/// The drawtext filters read font.ttf from ffmpeg's working folder.
fn datecode_filters(burn: &Burn, w: u32, h: u32) -> Vec<String> {
    let _ = w;
    let h = h as f64;
    let size = (h * DC_SIZE).round_ties_even().max(12.0) as i64;
    let emb = (h / 1080.0).round_ties_even() as i64;    // a white border of this width thickens the regular font to the camera's weight
    let outl = (h / 720.0).round_ties_even().max(2.0) as i64;       // width of the black outline (thin, like the camera)

    let piece = |text: &str, x_off: f64, top: f64, extra: &str| -> (Option<String>, String) {
        let x = format!("x='w*{DC_RIGHT:?}+{:.2}-text_w'", x_off * h + DC_BEARING * size as f64);
        let base = format!("drawtext=fontfile=font.ttf:fontsize={size}:text='{text}':{x}:y='h*{top:?}'{extra}");
        if emb > 0 {
            (Some(format!("{base}:fontcolor=black:borderw={}:bordercolor=black", emb + outl)),
             format!("{base}:fontcolor=white:borderw={emb}:bordercolor=white"))
        } else {
            (None, format!("{base}:fontcolor=white:borderw={outl}:bordercolor=black"))
        }
    };
    // all outlines first, so a neighbour's outline never covers a digit
    let lay = |pieces: Vec<(Option<String>, String)>| -> Vec<String> {
        let (outlines, digits): (Vec<Option<String>>, Vec<String>) = pieces.into_iter().unzip();
        outlines.into_iter().flatten().chain(digits).collect()
    };

    let segs = date_segments(burn.offset, burn.duration);
    let mut date = Vec::new();
    for &(a, b, day) in &segs {
        let when = if segs.len() == 1 {
            String::new()
        } else {
            format!(":enable='gte(t,{a:.3})*lt(t,{:.3})'", b.unwrap_or(1e9))
        };
        let dash = DC_DATE_TOP + DC_DASH_DROP;
        date.push(piece(&day.year().to_string(), DC_X_YEAR, DC_DATE_TOP, &when));
        date.push(piece("-", DC_X_DASH2, dash, &when));
        date.push(piece(&day.month().to_string(), DC_X_MONTH, DC_DATE_TOP, &when));
        date.push(piece("-", DC_X_DASH1, dash, &when));
        date.push(piece(&day.day().to_string(), DC_X_DAY, DC_DATE_TOP, &when));
    }
    let whole = burn.offset.floor() as i64;
    let frac = burn.offset - whole as f64;

    // the running time from the clip's own timestamps
    let clock = |fmt: &str| format!("%{{pts\\:gmtime\\:{whole}\\:{fmt}}}");

    let mut time = lay(vec![
        piece(&clock("%H"), DC_X_HOUR, DC_TIME_TOP, ""),
        piece(&format!("\\:{}", clock("%M")), DC_X_MIN, DC_TIME_TOP, ""),     // a literal colon needs \: even in quotes
        piece(&format!("\\:{}", clock("%S")), DC_X_SEC, DC_TIME_TOP, ""),
    ]);
    if frac > 0.001 {           // line the clock's second boundaries up with the camera's, then undo the shift
        time.insert(0, format!("setpts=PTS+{frac:.4}/TB"));
        time.push(format!("setpts=PTS-{frac:.4}/TB"));
    }
    let mut out = lay(date);
    out.extend(time);
    out
}

/// ffmpeg arguments that pick the video stream, run the filters and burn the date in.
pub fn video_graph_args(pre: &[String], burn: Option<&Burn>, post: &[String], w: u32, h: u32) -> Args {
    let mut chain = pre.to_vec();
    if let Some(burn) = burn {
        chain.extend(datecode_filters(burn, w, h));
    }
    chain.extend_from_slice(post);
    let mut a = args!["-map", "0:v:0"];
    if !chain.is_empty() {
        a.extend(args!["-vf", chain.join(",")]);
    }
    a
}

/// Offer to burn the recording date into the video, and say clearly what was or wasn't found.
pub fn ask_burn(clips: &[&Clip]) -> Result<bool> {
    let dated: Vec<NaiveDateTime> = clips.iter().filter_map(|c| c.first).collect();
    if let (Some(a), Some(b)) = (dated.iter().min(), dated.iter().max()) {
        let model = clips.iter().map(|c| c.model.as_str()).find(|m| !m.is_empty()).unwrap_or("");
        let span = if a == b {
            a.format("%d-%m-%Y %H:%M:%S").to_string()
        } else {
            format!("{} to {}", a.format("%d-%m-%Y %H:%M"), b.format("%d-%m-%Y %H:%M"))
        };
        kv("Recorded", &format!("{span}   {}", escape(model)));
    } else {
        console::print("[yellow]No recording date was found in the video of these files.[/yellow]");
    }
    if find_font().is_none() {
        console::print("[yellow]No usable font was found on this computer, the date can't be drawn.[/yellow]");
        return Ok(false);
    }
    confirm("Burn the recording date and time into the video (Handycam style)?", !dated.is_empty())
}

fn parse_stamp(t: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(t.trim(), "%Y-%m-%d %H:%M:%S").ok().filter(|d| (1..=9999).contains(&d.year()) && d.nanosecond() < 1_000_000_000)
}

/// What the camera's clock showed when a clip started, going by the file's date: that is when the recording ended.
fn offset_from_mtime(modified: SystemTime, duration: f64) -> f64 {
    let end = DateTime::<Local>::from(modified).naive_local();
    end.and_utc().timestamp() as f64 - duration
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Missing { Mtime, Manual, Skip }

/// Burn settings per clip; None for a clip to skip. Clips with no usable date are never given a made-up one silently.
pub fn plan_burn(clips: &[(PathBuf, Clip)]) -> Result<HashMap<PathBuf, Option<Burn>>> {
    let font = find_font().unwrap_or_default();
    let burn = |offset, duration| Some(Burn { offset, font: font.clone(), duration });
    let mut out = HashMap::new();
    let mut missing = Vec::new();
    for (f, c) in clips {
        match c.offset {
            Some(offset) => { out.insert(f.clone(), burn(offset, c.duration)); }
            None => missing.push((f, c)),
        }
    }
    if !missing.is_empty() {
        let names: Vec<String> = missing.iter().take(5).map(|(f, _)| name_of(f)).collect();
        let more = if missing.len() > 5 { "..." } else { "" };
        console::print(&format!("[yellow]{} clip(s) contain no recording date: {}[/yellow]", missing.len(),
                                escape(&(names.join(", ") + more))));
        let mut options = vec![choice("Use the file's modified date (it is when the recording ENDED, may be off)", Missing::Mtime),
                               choice("Skip these clips", Missing::Skip)];
        if missing.len() == 1 {
            options.insert(1, choice("Type the start date and time myself", Missing::Manual));
        }
        let how = select("What should be used for them?", options, None)?;
        for (f, c) in missing {
            let offset = match how {
                Missing::Skip => {
                    out.insert(f.clone(), None);
                    continue;
                }
                Missing::Manual => {
                    let check = |t: &str| match parse_stamp(t) {
                        Some(_) => Ok(()),
                        None => Err("Use the format 2026-06-19 17:01:32".to_string()),
                    };
                    let s = crate::prompts::text("Start date and time (YYYY-MM-DD HH:MM:SS)", "", Some(&check))?;
                    match parse_stamp(&s) {
                        Some(d) => d.and_utc().timestamp() as f64,
                        None => return fail("Use the format 2026-06-19 17:01:32"),
                    }
                }
                Missing::Mtime => offset_from_mtime(f.metadata()?.modified()?, c.duration),
            };
            out.insert(f.clone(), burn(offset, c.duration));
        }
    }
    Ok(out)
}

/// Quality, encode speed and audio handling for the high-quality burn-in. Any question can go back.
pub fn ask_burn_quality(config: &mut Config) -> Result<BurnQuality> {
    let (mut crf, mut preset, mut audio): (Option<u32>, Option<&'static str>, Option<AudioMode>) = (None, None, None);
    let mut i = 0i32;
    while (0..3).contains(&i) {
        let back_ok = i > 0;
        match i {
            0 => {
                // a saved value that isn't one of the choices gives no default
                let default = crf.or_else(|| match config.get("burn_crf") {
                    None => Some(18),
                    Some(v) => v.as_f64().and_then(|x| BURN_QUALITY.iter().map(|q| q.1).find(|q| *q as f64 == x)),
                });
                let choices = BURN_QUALITY.iter().map(|(t, v)| choice(*t, *v)).collect();
                let Some(val) = select_back("Quality", choices, back_ok, default.as_ref())? else {
                    i -= 1;
                    continue;
                };
                crf = Some(val);
            }
            1 => {
                let default = preset.or_else(|| match config.get("burn_preset") {
                    None => Some("medium"),
                    Some(v) => BURN_SPEEDS.iter().map(|s| s.1).find(|s| Some(*s) == v.as_str()),
                });
                let choices = BURN_SPEEDS.iter().map(|(t, v)| choice(*t, *v)).collect();
                let Some(val) = select_back("Encoding speed", choices, back_ok, default.as_ref())? else {
                    i -= 1;
                    continue;
                };
                preset = Some(val);
            }
            _ => {
                let default = audio.or_else(|| match config.get("convert_audio") {
                    None => Some(AudioMode::Keep),
                    Some(v) => v.as_str().and_then(AudioMode::parse),
                });
                let choices = vec![choice("Keep original audio", AudioMode::Keep),
                                   choice("Convert to AAC 256 kbps (plays on more devices)", AudioMode::Aac)];
                let Some(val) = select_back("Audio", choices, back_ok, default.as_ref())? else {
                    i -= 1;
                    continue;
                };
                audio = Some(val);
            }
        }
        i += 1;
    }
    // the first question has no Back, so the loop only ends with every answer given
    let q = BurnQuality {
        crf: crf.unwrap_or(18),
        preset: preset.unwrap_or("medium").to_string(),
        audio: audio.unwrap_or(AudioMode::Keep),
    };
    config.insert("burn_crf".into(), q.crf.into());
    config.insert("burn_preset".into(), q.preset.clone().into());
    config.insert("convert_audio".into(), q.audio.name().into());
    save_config(config);
    Ok(q)
}

/// Re-encode to H.264 MP4 with the date burned in, keeping resolution, frame rate and all audio.
#[allow(clippy::too_many_arguments)]
pub fn burn_quality(inp: &Path, dst_dir: &Path, stem: &str, info: &Info, burn: &Burn, q: &BurnQuality, lane: &Lane, threads: Option<usize>) -> Result<PathBuf> {
    let Some(v) = video_stream(info) else { return fail("No video stream in this file") };
    let duration = get_duration(info)?;
    let mut w = int(v, "width").unwrap_or(1920).max(0) as u32;
    let h = int(v, "height").unwrap_or(1080).max(0) as u32;
    let acodecs = audio_codecs(info);
    let (mut a_args, _, bad) = plan_audio(&acodecs, Container::Mp4, q.audio);
    if let Some(bad) = bad {
        lane.note(&format!("[yellow]  {} audio can't go into MP4, converting the audio to AAC 256 kbps[/yellow]", escape(bad)));
        a_args = plan_audio(&acodecs, Container::Mp4, AudioMode::Aac).0;
    }

    let mut pre = Vec::new();
    if is_interlaced(inp, v) {
        pre.push("bwdif=mode=send_frame:parity=auto:deint=interlaced".to_string());     // keeps the frame rate (29.97i -> 29.97p)
        lane.tag("deinterlaced");
    }
    let f = sar_factor(v);
    if f != 1.0 {               // anamorphic clips (for example 1440x1080) need square pixels for the text to look right
        w = ((w as f64 * f / 2.0).round_ties_even() * 2.0).max(2.0) as u32;
        pre.push(format!("scale={w}:{h},setsar=1"));
    }
    let meta = creation_meta(info, inp)?;
    let td = temp_in(dst_dir, ".tmp_burn_")?;
    std::fs::copy(&burn.font, td.path().join("font.ttf"))?;
    let out_try = td.path().join("out.mp4");
    lane.stage("encoding");
    let mut a = args!["-i", inp];
    a.extend(video_graph_args(&pre, Some(burn), &[], w, h));
    a.extend(args!["-map", "0:a?", "-dn", "-c:v", "libx264", "-crf", q.crf, "-preset", &q.preset, "-pix_fmt", "yuv420p"]);
    if let Some(n) = threads.filter(|n| *n > 0) {
        a.extend(args!["-threads", n]);
    }
    a.extend(a_args);
    a.extend(args!["-movflags", "+faststart"]);
    a.extend(meta);
    a.extend(args![&out_try]);
    run_ffmpeg(&a, Some(lane), Some(duration), Some(td.path()))?;
    let dst = place(&out_try, dst_dir, stem, ".mp4")?;
    copy_file_date(inp, &dst);
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn stamp(s: &str) -> NaiveDateTime {
        parse_stamp(s).unwrap()
    }

    fn mdpm(second: u8) -> Vec<u8> {
        let mut d = b"MDPM\x05".to_vec();
        d.extend([0x18, 0x00, 0x20, 0x26, 0x06]);
        d.extend([0x19, 0x19, 0x17, 0x01, second]);
        d.extend([0xE4, b'H', b'D', b'R', b'-']);
        d.extend([0xE5, b'C', b'X', 0xFF, b'0']);
        d.extend([0xE6, 0, 0, 0, 0]);
        d
    }

    #[test]
    fn mdpm_block() {
        assert_eq!(parse_mdpm(&mdpm(0x32)), Some((stamp("2026-06-19 17:01:32"), "HDR-CX\u{FFFD}0".to_string())));
        assert_eq!(parse_mdpm(&mdpm(0x61)), None);             // no 61st second
        assert_eq!(parse_mdpm(&mdpm(0x32)[..9]), None);        // cut off
        assert_eq!(parse_mdpm(b"MDPM"), None);
        assert_eq!(parse_mdpm(b"XXXX\x02"), None);
    }

    /// A transport packet of PID 0x1011 with 184 bytes of payload.
    fn packet(size: usize, start: bool, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; size - 188];
        p.extend([0x47, if start { 0x50 } else { 0x10 }, 0x11, 0x10]);
        p.extend_from_slice(payload);
        p.resize(size, 0xEE);
        p
    }

    fn pes(pts: u64, data: &[u8]) -> Vec<u8> {
        let mut p = vec![0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5];
        p.extend([0x21 | ((pts >> 29) & 0x0E) as u8, (pts >> 22) as u8, ((pts >> 14) | 1) as u8, (pts >> 7) as u8, ((pts << 1) | 1) as u8]);
        p.extend_from_slice(data);
        p
    }

    #[test]
    fn pictures_of_a_transport_stream() {
        for size in [188, 192] {
            let mut file = Vec::new();
            let other = |p: &mut Vec<u8>| { let at = p.len() - 188 + 2; p[at] = 0x12; };     // another PID
            for i in 0..3000u64 {           // more than one read of 2048 packets
                let mut p = if i % 500 == 0 {
                    packet(size, true, &pes(90_000 * i + 7, &[(i / 100) as u8; 8]))
                } else {
                    packet(size, false, &[0xAB; 184])
                };
                if i % 7 == 3 && i % 500 != 0 {
                    other(&mut p);
                }
                file.extend(p);
            }
            let mut got = Vec::new();
            picture_starts(&mut Cursor::new(&file), 0x1011, 300, |pts, buf| {
                got.push((pts, buf.len(), buf[0]));
                true
            }).unwrap();
            // 170 bytes after the PES header, then whole packets of 184 until there are 300
            assert_eq!(got, (0..6).map(|n| (90_000 * 500 * n + 7, 354, (n * 5) as u8)).collect::<Vec<_>>(), "{size}");
            let mut seen = 0;
            picture_starts(&mut Cursor::new(&file), 0x1011, 300, |_, _| { seen += 1; seen < 2 }).unwrap();
            assert_eq!(seen, 2);
        }
    }

    #[test]
    fn reading_the_stamps() {
        let mut sei = MDPM_UUID.to_vec();
        sei.extend(mdpm(0x32));
        let mut file = packet(192, true, &pes(90_000 * 3, &sei));
        file.extend(packet(192, true, &pes(90_000 * 4, b"no stamp")));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("00000.MTS");
        std::fs::write(&path, file).unwrap();
        let (samples, model) = read_mdpm(&path, 0x1011, 1.0).unwrap();
        assert_eq!(samples, [(2.0, stamp("2026-06-19 17:01:32"))]);
        assert!(model.starts_with("HDR-"));
        let info = serde_json::json!({"streams": [{"codec_type": "video", "id": "0x1011"}],
                                      "format": {"format_name": "mpegts", "start_time": "1.000000", "duration": "9.5"}});
        let clip = inspect_clip(&path, &info);
        assert_eq!((clip.first, clip.duration), (Some(samples[0].1), 9.5));
        assert_eq!(clip.offset, Some(samples[0].1.and_utc().timestamp() as f64 - 2.0 + 0.5));
    }

    #[test]
    fn the_clock_fits_all_stamps() {
        let t = |s| stamp(s);
        let base = t("2026-06-19 17:00:00").and_utc().timestamp() as f64;
        assert_eq!(fit_offset(&[]), None);
        // the second changes between 0.4 and 0.8
        let samples = [(0.0, t("2026-06-19 17:00:00")), (0.4, t("2026-06-19 17:00:00")), (0.8, t("2026-06-19 17:00:01"))];
        assert!((fit_offset(&samples).unwrap() - (base + 0.4)).abs() < 1e-6);
        // stamps that contradict each other: the latest start wins
        let samples = [(0.0, t("2026-06-19 17:00:00")), (0.0, t("2026-06-19 17:00:05"))];
        assert_eq!(fit_offset(&samples), Some(base + 5.0));
    }

    #[test]
    fn midnight_splits_the_date() {
        let night = stamp("2026-12-31 23:59:50").and_utc().timestamp() as f64;
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(date_segments(night, 5.0), [(0.0, None, day(2026, 12, 31))]);
        assert_eq!(date_segments(night, 30.0), [(0.0, Some(10.0), day(2026, 12, 31)), (10.0, None, day(2027, 1, 1))]);
        assert_eq!(date_segments(night + 0.25, 100_000.0).len(), 3);
    }

    #[test]
    fn typed_dates() {
        assert_eq!(parse_stamp(" 2026-06-19 17:01:32 "), parse_stamp("2026-6-19 17:1:32"));
        for bad in ["", "2026-06-19", "2026-06-19 25:00:00", "2026-13-01 00:00:00", "2026-06-19 17:01:60"] {
            assert_eq!(parse_stamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn file_date_as_local_time() {
        let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs_f64(1_781_888_492.75);
        let local = DateTime::<Local>::from(at).offset().local_minus_utc() as f64;
        assert_eq!(offset_from_mtime(at, 10.5), 1_781_888_492.0 + local - 10.5);
    }

    /// The strings are compared with what Python's datecode_filters gives for the same input.
    #[test]
    fn datecode_matches_python() {
        let Ok(python) = std::env::var("RATECAP_PY") else { return };
        let cases = [(1_781_888_492.0, 10.0, 1920, 1080), (1_781_888_492.4321, 5.0, 1280, 720), (1_798_761_590.25, 30.0, 1920, 1080),
                     (1_798_761_590.0, 200_000.0, 640, 360), (86_399.9999999, 3.0, 960, 540), (1_000_000_000.001, 4.0, 2880, 1620),
                     (1_781_888_492.999999, 0.0, 3840, 2160), (978_307_199.5, 2.0, 160, 90), (1_781_888_492.5, 9.0, 1440, 1080)];
        let script = r#"
import sys, types
sys.path.insert(0, sys.argv[1])
def stub(name, **attrs):
    m = types.ModuleType(name)
    m.__dict__.update(attrs)
    sys.modules[name] = m
class Any_:
    def __init__(self, *a, **k): pass
    def __call__(self, *a, **k): return Any_()
    def __getattr__(self, n): return Any_()
# only the filter builder is needed, so everything to do with the terminal is left out
stub("rich"); stub("rich.console", Console=Any_); stub("rich.theme", Theme=Any_); stub("rich.markup", escape=str)
stub("questionary", Choice=Any_)
stub("ratecap.progress", UI=Any_)
stub("ratecap.prompts", **{n: Any_() for n in ("BACK", "ask", "kv", "qconfirm", "qselect", "qselect_back", "qtext")})
from ratecap.avchd import datecode_filters
offset, duration, w, h = float(sys.argv[2]), float(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5])
print("\n".join(datecode_filters({"offset": offset, "duration": duration}, w, h)))
"#;
        for (offset, duration, w, h) in cases {
            let out = std::process::Command::new("python3").args(["-I", "-B", "-c", script, &python])
                .args([format!("{offset:?}"), format!("{duration:?}"), format!("{w}"), format!("{h}")]).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let theirs = String::from_utf8(out.stdout).unwrap();
            let mine = datecode_filters(&Burn { offset, duration, font: PathBuf::new() }, w, h).join("\n");
            assert_eq!(mine, theirs.trim_end(), "{offset} {duration} {w}x{h}");
        }
    }
}
