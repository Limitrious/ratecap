//! Compressing video, audio and images to a target file size.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::args;
use crate::avchd::video_graph_args;
use crate::common::{copy_file_date, ext_of, fmt_size, short_number, stem_of};
use crate::convert::{place, temp_in};
use crate::ffmpeg::{has_filter, run_ffmpeg, Args, NULL_DEVICE};
use crate::media::{
    alpha_plane, audio_stream, detect_type, get_duration, get_fps, hdr_name, int, is_interlaced, number, range_bytes,
    sar_factor, size_of, text, video_stream, Alpha, Info,
};
use crate::progress::Lane;
use crate::types::*;

// FORMATS - each one only appears for inputs it can actually be made from
const fn format(name: &'static str, ext: &'static str, kind: Kind, gpu: Option<&'static str>, group: &'static str) -> Format {
    Format { name, ext, kind, gpu, group }
}

pub static FORMATS: &[Format] = &[
    format("MP4", ".mp4", Kind::Video, Some("h264"), "Moderate efficiency • Compatible with everything"),
    format("HEVC MP4", ".mp4", Kind::Video, Some("hevc"), "High efficiency (H.265) • Phones, TVs and newer PCs"),
    format("WebM", ".webm", Kind::Video, None, "High efficiency • Good compatibility"),
    format("AV1 MKV", ".mkv", Kind::Video, Some("av1"), "Ultra high efficiency (AV1) • Modern (Discord friendly)"),
    format("MP3", ".mp3", Kind::Audio, None, "Very poor efficiency • Universal"),
    format("M4A", ".m4a", Kind::Audio, None, "Moderate efficiency • Compatible with everything"),
    format("OGG", ".ogg", Kind::Audio, None, "High efficiency • Good compatibility"),
    format("PNG/JPEG", ".png", Kind::Image, None, "Moderate efficiency • PNG if it fits, else JPEG"),
    format("WebP", ".webp", Kind::Image, None, "High efficiency • Modern"),
    format("AVIF", ".avif", Kind::Image, None, "Ultra high efficiency (AV1) • Modern browsers"),
];

const ADAPTIVE_MIN_SCALE: f64 = 0.7;    // adaptive fps drops frames before letting resolution fall below 70%
const ADAPTIVE_MIN_FPS: u64 = 24;

/// (video codec, audio codec, family)
fn video_codecs(name: &str) -> (&'static str, &'static str, &'static str) {
    match name {
        "HEVC MP4" => ("libx265", "aac", "x265"),
        "WebM" => ("libvpx-vp9", "libopus", "vp9"),
        "AV1 MKV" => ("libsvtav1", "libopus", "svtav1"),
        _ => ("libx264", "aac", "x264"),
    }
}

/// A CPU family ("x264") or a GPU one ("hevc_amf", listed under "hevc").
fn base_family(family: &str) -> &str {
    family.split('_').next().unwrap_or(family)
}

/// Minimum bits per pixel per frame we want before we start shrinking resolution.
fn min_bpp(family: &str) -> f64 {
    match base_family(family) {
        "x264" => 0.07,
        "x265" => 0.05,
        "vp9" => 0.06,
        "svtav1" => 0.05,
        "h264" => 0.09,
        "hevc" => 0.065,
        _ => 0.06,
    }
}

/// The encoders refuse to start above these, which a short clip with a big target would ask for.
fn max_kbps_of(family: &str) -> i64 {
    match base_family(family) {
        "x264" | "vp9" => 1_000_000,
        "x265" | "h264" => 400_000,
        "svtav1" => 100_000,
        _ => 200_000,
    }
}

/// (audio codec, min kbps, max kbps)
fn audio_codec(name: &str) -> (&'static str, i64, i64) {
    match name {
        "MP3" => ("libmp3lame", 32, 320),
        "OGG" => ("libopus", 24, 256),
        _ => ("aac", 32, 320),
    }
}

/// Most kbps for a video's (stereo) soundtrack, more is not audible.
fn soundtrack_max(codec: &str) -> i64 {
    if codec == "libopus" { 192 } else { 256 }
}

/// "even": first lift quiet parts and lower loud ones, then bring the whole to the loudness video sites use. loudnorm
/// alone leaves quiet stretches quiet for many seconds after a loud one.
const EVEN_FILTERS: &str = "dynaudnorm=f=300:g=15:m=12,loudnorm=I=-14:TP=-1.5:LRA=7";

/// What a file has to contain already to count as "in this format": (extensions, video codecs, audio codecs).
type Same = (&'static [&'static str], &'static [&'static str], &'static [&'static str]);

fn same_format(name: &str) -> Same {
    match name {
        "MP4" => (&[".mp4", ".m4v"], &["h264"], &["aac"]),
        "HEVC MP4" => (&[".mp4", ".m4v"], &["hevc"], &["aac"]),
        "WebM" => (&[".webm"], &["vp9"], &["opus", "vorbis"]),
        "AV1 MKV" => (&[".mkv"], &["av1"], &["opus"]),
        "MP3" => (&[".mp3"], &[], &["mp3"]),
        "M4A" => (&[".m4a"], &[], &["aac"]),
        "OGG" => (&[".ogg", ".oga", ".opus"], &[], &["opus", "vorbis"]),
        "PNG/JPEG" => (&[".png", ".jpg", ".jpeg"], &["png", "mjpeg"], &[]),
        "WebP" => (&[".webp"], &["webp"], &[]),
        _ => (&[".avif"], &["av1"], &[]),
    }
}

pub fn format_named(name: &str) -> Option<&'static Format> {
    FORMATS.iter().find(|f| f.name == name)
}

pub fn allowed_formats(kind: Kind, has_audio: bool) -> Vec<&'static Format> {
    FORMATS.iter().filter(|f| f.kind == kind || kind == Kind::Video && has_audio && f.kind == Kind::Audio).collect()
}

/// Width or height for arithmetic the way the encoders need it: `default` only when ffprobe says nothing.
fn side(v: &Value, key: &str, default: u32) -> u32 {
    int(v, key).map_or(default, |n| n.max(0) as u32)
}

// ── files that already fit ──

/// Whether a file is under the target with nothing else to change about it.
/// Keep: it can stay exactly as it is. Rewrap: only the container or the sound has to change, so the picture can be
/// copied without re-encoding. None: it has to be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fits { Keep, Rewrap }

pub fn already_fits(path: &Path, info: &Info, o: &Opts, burn: Option<&Burn>, trim: Option<Trim>) -> Option<Fits> {
    let kind = o.fmt.kind;
    let fits = path.metadata().is_ok_and(|m| m.len() <= o.target);
    if burn.is_some() || trim.is_some() || !fits || detect_type(info) != Some(kind) {
        return None;
    }
    if kind != Kind::Audio && o.saturation != 100.0 {
        return None;
    }
    let (exts, vcodecs, acodecs) = same_format(o.fmt.name);
    let (v, a) = (video_stream(info), audio_stream(info));
    if kind != Kind::Audio && !v.is_some_and(|v| vcodecs.contains(&text(v, "codec_name"))) {
        return None;
    }
    let new_sound = a.is_some() && (o.sound == Sound::Even || o.sound == Sound::Mute && kind == Kind::Video);
    if new_sound && kind == Kind::Audio {
        return None;
    }
    if kind != Kind::Image && !new_sound && a.is_some_and(|a| !acodecs.contains(&text(a, "codec_name"))) {
        return None;
    }
    if let (Kind::Video, Fps::Rate(fps), Some(v)) = (kind, o.fps, v) {
        let src = get_fps(v);
        if (fps.num as u128) * (src.den as u128) * 100 < (src.num as u128) * (fps.den as u128) * 99 {
            return None;
        }
    }
    if let (Kind::Video, Some(v)) = (kind, v) {
        let scale = fixed_scale(o.resolution, side(v, "width", 0) as f64, side(v, "height", 0) as f64);
        if scale.is_some_and(|s| s != 0.0 && s < 1.0) {
            return None;
        }
    }
    if exts.contains(&ext_of(path).as_str()) && !(new_sound && kind == Kind::Video) {
        return Some(Fits::Keep);
    }
    let v = v.filter(|_| kind == Kind::Video)?;
    (text(v, "pix_fmt") == "yuv420p" && hdr_name(v).is_none() && !is_interlaced(path, v)).then_some(Fits::Rewrap)
}

/// Copy the picture into the chosen container, and the sound too unless it has to change. None if that didn't work out
/// or came out over the target.
fn rewrap(inp: &Path, dst_dir: &Path, stem: &str, o: &Opts, info: &Info, lane: &Lane) -> Result<Option<PathBuf>> {
    let (ext, a) = (o.fmt.ext, audio_stream(info));
    let mut sound = args!["-map", "0:a:0?", "-c:a", "copy"];
    let mut note = "already fits, not re-encoded";
    if let (Some(a), true) = (a, o.sound != Sound::Keep) {
        note = "already fits, picture not re-encoded";
        sound = Args::new();
        if o.sound != Sound::Mute {
            sound = args!["-map", "0:a:0"];
            sound.extend(soundtrack_args(o, Some(a), soundtrack_kbps(Some(a), video_codecs(o.fmt.name).1, 1e9)));
        }
    }
    let td = temp_in(dst_dir, ".tmp_compress_")?;
    let out = td.path().join(format!("out{ext}"));
    lane.stage("Already fits · copying the picture without re-encoding");
    let mut args = args!["-i", inp, "-map", "0:v:0", "-dn", "-c:v", "copy"];
    args.extend(sound);
    args.extend(mux_args(o.fmt));
    args.extend(args![&out]);
    match run_ffmpeg(&args, Some(lane), Some(get_duration(info)?), None) {
        Err(Error::Ffmpeg(_)) => return Ok(None),
        other => other?,
    }
    if out.metadata()?.len() > o.target {
        return Ok(None);
    }
    lane.tag(note);
    place(&out, dst_dir, stem, ext).map(Some)
}

fn mux_args(fmt: &Format) -> Args {
    let mut a = if fmt.ext == ".mp4" { args!["-movflags", "+faststart"] } else { Args::new() };
    if fmt.name == "HEVC MP4" {
        a.extend(args!["-tag:v", "hvc1"]);      // Apple players only open HEVC with this tag
    }
    a
}

/// The input file, or only the part of it that is kept.
fn input_args(inp: &Path, trim: Option<Trim>) -> Args {
    let mut a = Args::new();
    if let Some(t) = trim {
        a.extend(args!["-ss", format!("{:.6}", t.start), "-t", format!("{:.6}", t.length)]);
    }
    a.extend(args!["-i", inp]);
    a
}

// ── video ──

/// Resize factor for a chosen resolution, None when ratecap decides. 720 means 720p: the short side, so it is the same
/// for upright phone videos. Never above 1.
fn fixed_scale(resolution: Resolution, w: f64, h: f64) -> Option<f64> {
    match resolution {
        Resolution::Auto => None,
        Resolution::Short(r) if w.min(h) > r as f64 => Some((r as f64 + 0.01) / w.min(h)),  // a hair more, because the
        _ => Some(1.0),                                                                    // sizes are rounded down to even
    }
}

/// A frame rate the way Python's {:g} writes it: six significant digits.
fn g(x: f64) -> String {
    let digits = (5 - x.abs().log10().floor() as i64).max(0) as usize;
    short_number(x, digits)
}

/// Output frame rate for the chosen mode, plus a short note (may be empty).
fn pick_fps(src: Rate, mode: Fps, video_kbps: f64, w: f64, h: f64, family: &str) -> (Rate, String) {
    match mode {
        Fps::Original => (src, String::new()),
        Fps::Auto => {
            // resolution factor the bitrate allows at frame rate f
            let scale_at = |f: Rate| (video_kbps * 1000.0 / (w * h * f.f64() * min_bpp(family))).sqrt();
            // only clean divisions (60 -> 30, 50 -> 25, 59.94 -> 29.97) so motion stays even
            let ladder: Vec<Rate> = [1, 2, 4].into_iter()
                .filter(|&k| k == 1 || src.divided_by(k) >= Rate::whole(ADAPTIVE_MIN_FPS))
                .map(|k| src.divided_by(k)).collect();
            let pick = ladder.iter().copied().find(|&f| scale_at(f) >= ADAPTIVE_MIN_SCALE)
                .unwrap_or_else(|| ladder.last().copied().unwrap_or(src));
            if pick == src {
                (src, String::new())
            } else {
                (pick, format!("{} -> {} fps", g(src.f64()), g(pick.f64())))
            }
        }
        Fps::Rate(mode) => {
            if (mode.num as u128) * (src.den as u128) * 100 > (src.num as u128) * (mode.den as u128) * 101 {
                (src, format!("kept {} fps (source is lower)", g(src.f64())))
            } else {
                (mode, String::new())
            }
        }
    }
}

fn video_enc_args(family: &str, vcodec: &str, level: Level, kbps: i64, threads: Option<usize>) -> Args {
    let i = level.index();
    let gpu_other = !matches!(family, "x264" | "x265" | "vp9" | "svtav1") && !family.ends_with("_nvenc");
    // AMD and Intel take nv12, and need a peak rate for variable bitrate
    let mut a = args!["-c:v", vcodec, "-b:v", format!("{kbps}k"), "-pix_fmt", if gpu_other { "nv12" } else { "yuv420p" }];
    match family {
        "x264" => a.extend(args!["-preset", ["ultrafast", "veryfast", "medium", "veryslow"][i]]),
        "x265" => a.extend(args!["-preset", ["ultrafast", "veryfast", "medium", "slow"][i]]),
        "vp9" => a.extend(args!["-deadline", "good", "-cpu-used", [5, 3, 2, 1][i], "-row-mt", "1"]),
        "svtav1" => a.extend(args!["-preset", [12, 8, 5, 2][i]]),
        f if f.ends_with("_nvenc") => a.extend(args!["-preset", ["p1", "p3", "p5", "p7"][i], "-rc", "vbr"]),
        f => {
            a.extend(args!["-maxrate", format!("{}k", kbps * 3 / 2), "-bufsize", format!("{}k", kbps * 2)]);
            if f.ends_with("_amf") {
                a.extend(args!["-usage", "transcoding", "-quality", ["speed", "speed", "balanced", "quality"][i], "-rc", "vbr_peak"]);
            } else {
                a.extend(args!["-preset", ["veryfast", "faster", "medium", "veryslow"][i]]);
            }
        }
    }
    // capped when several encodes run at once, so they share the CPU instead of fighting for it (x265: see below)
    if let Some(threads) = threads.filter(|t| *t > 0 && family != "x265") {
        a.extend(args!["-threads", threads]);
    }
    a
}

/// x265 takes these in its own way. The stats file is a plain name in ffmpeg's working folder, because a Windows
/// path has a colon in it and that separates the parameters.
fn x265_params(threads: Option<usize>, pass_n: u32) -> Args {
    let mut p = vec!["log-level=error".to_string()];
    if let Some(threads) = threads.filter(|t| *t > 0) {
        p.push(format!("pools={threads}"));
    }
    if pass_n > 0 {
        p.push(format!("pass={pass_n}"));
        p.push("stats=x265.log".into());
    }
    args!["-x265-params", p.join(":")]
}

/// Resize by `factor` to even dimensions. It works from the size of the picture that arrives (iw/ih), because
/// ffmpeg turns phone videos upright first and then width and height are swapped compared to what ffprobe says.
fn scale_filter(factor: f64) -> String {
    format!("scale=w='max(2,trunc(iw*{factor:?}/2)*2)':h='max(2,trunc(ih*{factor:?}/2)*2)':flags=lanczos")
}

/// HDR to normal (SDR, BT.709) color filters for a video stream. setparams fills in what some files leave out about
/// their colors.
pub fn tonemap_filters(v: &Value) -> Vec<String> {
    let first = format!("setparams=color_primaries=bt2020:color_trc={}:colorspace=bt2020nc", text(v, "color_transfer"));
    let mut all = vec![first];
    all.extend(["zscale=t=linear:npl=100", "format=gbrpf32le",
                "zscale=p=bt709", "tonemap=tonemap=hable:desat=0", "zscale=t=bt709:m=bt709:r=tv", "format=yuv420p",
                "sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA", "sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL"]
               .map(String::from));
    all
}

fn bt709_args() -> Args {
    args!["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709"]
}

/// Bitrate for a video's audio: 12% of the budget up to 128 kbps, then 6% up to what the codec can make use of.
/// Never much above what the source has.
fn soundtrack_kbps(a: Option<&Value>, codec: &str, budget_kbps: f64) -> i64 {
    let Some(a) = a else { return 0 };
    let mut kbps = ((budget_kbps * 0.12) as i64).min(128).max(32);
    if kbps == 128 {
        kbps = soundtrack_max(codec).min((budget_kbps * 0.06) as i64).max(128);
    }
    match number(a, "bit_rate").filter(|s| *s != 0.0) {
        Some(src) => kbps.min(((src / 1000.0) as i64).max(128)),
        None => kbps,
    }
}

fn channels(a: &Value) -> i64 {
    int(a, "channels").filter(|n| *n != 0).unwrap_or(2).min(2)
}

/// Encoder and filter arguments for a video's audio.
fn soundtrack_args(o: &Opts, a: Option<&Value>, kbps: i64) -> Args {
    let Some(a) = a else { return Args::new() };
    let mut args = sound_filter_args(o, a, "");
    args.extend(args!["-c:a", video_codecs(o.fmt.name).1, "-b:a", format!("{kbps}k"), "-ac", channels(a).to_string()]);
    args
}

/// -af for evening out the volume, followed by the `last` filter if there is one.
fn sound_filter_args(o: &Opts, a: &Value, last: &str) -> Args {
    let mut filters = Vec::new();
    if o.sound == Sound::Even {
        let rate = int(a, "sample_rate").filter(|r| *r != 0).unwrap_or(48000).min(48000);     // loudnorm puts out 192 kHz
        filters.push(EVEN_FILTERS.to_string());
        filters.push(format!("aresample={rate}"));
    }
    if !last.is_empty() {
        filters.push(last.to_string());
    }
    if filters.is_empty() { Args::new() } else { args!["-af", filters.join(",")] }
}

/// One finished attempt.
struct Try {
    size: u64,
    n: u32,
    path: PathBuf,
}

/// The bitrate to try next. points: (size, kbps) of the tries so far, the latest one last.
fn next_kbps(points: &[(u64, i64)], goal: u64, audio_bytes: f64) -> i64 {
    let video = |size: u64| (size as f64 - audio_bytes).max(1.0);       // only this part follows the bitrate
    let mut over: Vec<(u64, i64)> = points.iter().copied().filter(|p| p.0 > goal).collect();
    over.sort_unstable();
    let under = points.iter().copied().filter(|p| p.0 <= goal).max();
    // more careful each time it comes out too big, unless a smaller one is there already
    let aim = match over.len() {
        _ if under.is_some() => 0.975,
        0 | 1 => 0.975,
        2 => 0.95,
        _ => 0.90,
    };
    let want = (goal as f64 * aim - audio_bytes).max(1.0);
    if let (Some(lo), Some(hi)) = (under, over.first()) {
        // one on each side: go in between, as size does not always follow the bitrate evenly
        if lo.1 < hi.1 && video(lo.0) < want {
            return (lo.1 as f64 + (hi.1 - lo.1) as f64 * (want - video(lo.0)) / (video(hi.0) - video(lo.0))) as i64;
        }
    } else if let [a, b, ..] = over[..] {
        if a.1 < b.1 {
            // too big twice: see how much the lower bitrate helped (VP9 close to its limit hardly gets smaller)
            let slope = (video(b.0) / video(a.0)).ln() / (b.1 as f64 / a.1 as f64).ln();
            return (a.1 as f64 * (want / video(a.0)).powf(1.0 / slope.clamp(0.35, 1.0)).max(0.5)) as i64;
        }
    }
    let Some(&(size, kbps)) = points.last() else { return 0 };
    (kbps as f64 * want / video(size)) as i64
}

#[allow(clippy::too_many_arguments)]
fn compress_video(inp: &Path, dst_dir: &Path, stem: &str, o: &Opts, info: &Info, lane: &Lane, burn: Option<&Burn>,
                  threads: Option<usize>, trim: Option<Trim>) -> Result<PathBuf> {
    let (fmt, level, target) = (o.fmt, o.level, o.target);
    let Some(v) = video_stream(info) else { return fail("No video stream in this file") };
    let a = if o.sound == Sound::Mute { None } else { audio_stream(info) };
    let duration = match trim {
        Some(t) => t.length,
        None => get_duration(info)?,
    };

    // ── codec ──
    let (cpu_codec, acodec, cpu_family) = video_codecs(fmt.name);
    let gpu_name = fmt.gpu.filter(|_| o.encoder != Encoder::Cpu).map(|g| format!("{g}_{}", o.encoder.name()));
    let vcodec = gpu_name.as_deref().unwrap_or(cpu_codec);
    let family = gpu_name.as_deref().unwrap_or(cpu_family);
    let mut two_pass = o.two_pass && gpu_name.is_none();
    let max_kbps = max_kbps_of(family);

    // ── bitrate budget (3% kept back for container overhead) ──
    let mut budget_kbps = target as f64 * 8.0 / 1000.0 / duration * 0.97;
    let mut audio_kbps = soundtrack_kbps(a, acodec, budget_kbps);
    let mut video_kbps = (budget_kbps - audio_kbps as f64) as i64;
    if video_kbps < 30 {
        return fail(format!("{} is too small for {duration:.0}s of video - pick a bigger target", fmt_size(target)));
    }
    video_kbps = video_kbps.min(max_kbps);

    // ── resolution: shrink only as far as needed to keep enough bits per pixel ──
    let (mut w, h) = (side(v, "width", 1920), side(v, "height", 1080));
    let mut sar_filter = None;
    if burn.is_some() {             // anamorphic clips (for example 1440x1080) need square pixels for the text to look right
        let f = sar_factor(v);
        if f != 1.0 {
            w = ((w as f64 * f / 2.0).round_ties_even() * 2.0).max(2.0) as u32;
            sar_filter = Some(format!("scale={w}:{h},setsar=1"));
        }
    }
    let (wf, hf) = (w as f64, h as f64);
    let short = wf.min(hf);
    let src_fps = get_fps(v);
    let fixed = fixed_scale(o.resolution, wf, hf);
    let shown = fixed.filter(|f| *f != 0.0).unwrap_or(1.0);
    let (out_fps, fps_note) = pick_fps(src_fps, o.fps, video_kbps as f64, wf * shown, hf * shown, family);
    if !fps_note.is_empty() {
        lane.tag(&fps_note);
    }
    let mut factor = (video_kbps as f64 * 1000.0 / (wf * hf * out_fps.f64().min(120.0) * min_bpp(family))).sqrt();
    factor = factor.max((240.0 / short).min(1.0)).min(1.0);     // never below 240p short side, never upscale
    if let Some(fixed) = fixed {
        if factor < fixed * 0.5 {
            lane.note(&format!("[yellow]  {}: {}p is a lot for {}, it may look blocky (automatic would pick about {}p)[/yellow]",
                               lane.name(), (short * fixed).round_ties_even(), fmt_size(target), (short * factor).round_ties_even()));
        }
        if let Resolution::Short(r) = o.resolution {
            if r > w.min(h) {
                lane.tag(&format!("kept {}p (source is smaller)", w.min(h)));
            }
        }
        factor = fixed;
    }
    let even = |x: f64| ((x * factor) as u32 / 2 * 2).max(2);
    let (new_w, new_h) = (even(wf), even(hf));

    // ── never make a file bigger than it was: a small source lowers the bitrate (not the resolution) ──
    let (mut goal, mut capped) = (target, false);
    let src_size = match trim {
        Some(t) => range_bytes(inp, t),
        None => Some(inp.metadata()?.len()),
    };
    if let Some(src_size) = src_size.filter(|s| *s > 0 && *s < target) {
        (goal, capped) = (src_size, true);
        budget_kbps = goal as f64 * 8.0 / 1000.0 / duration * 0.95;
        audio_kbps = if a.is_some() { audio_kbps.min(((budget_kbps * 0.35) as i64).max(32)) } else { 0 };
        video_kbps = video_kbps.min(((budget_kbps - audio_kbps as f64) as i64).max(30));
    }
    let audio_bytes = audio_kbps as f64 * 1000.0 / 8.0 * duration;

    let (mut pre, mut post, mut color) = (Vec::new(), Vec::new(), Args::new());
    if is_interlaced(inp, v) {
        pre.push("bwdif=mode=send_frame:parity=auto:deint=interlaced".to_string());
        lane.tag("deinterlaced");
    }
    pre.extend(sar_filter);
    if out_fps != src_fps {
        post.push(format!("fps={}/{}", out_fps.num, out_fps.den));
    }
    if (new_w, new_h) != (w, h) {
        post.push(scale_filter(factor));
    }
    if hdr_name(v).is_some() {
        if has_filter("zscale") && has_filter("tonemap") {
            post.extend(tonemap_filters(v));
            color = bt709_args();
            lane.tag("HDR to normal color");
        } else {
            lane.once("hdr", "[yellow]This ffmpeg can't convert HDR (no zscale filter), colors may look wrong. \
                              The full build from gyan.dev has it.[/yellow]");
        }
    }
    if o.saturation != 100.0 {
        post.push(format!("eq=saturation={:.2}", o.saturation / 100.0));
    }
    // the frame rate mode must be the same in both passes: left alone, pass 1 (null output) and pass 2 (MP4) pick
    // different ones, and a single extra frame makes x264 fail or ffmpeg freeze (seen with MKV files)
    // the date is burned in at full resolution, then scaled together with the picture
    let mut src = input_args(inp, trim);
    src.extend(video_graph_args(&pre, burn, &post, w, h));
    if a.is_some() {
        src.extend(args!["-map", "0:a:0"]);
    }
    src.extend(args!["-dn"]);
    src.extend(color);
    src.extend(args!["-fps_mode", if fmt.ext == ".mp4" { "cfr" } else { "vfr" }]);
    let audio_args = soundtrack_args(o, a, audio_kbps);
    let mux = mux_args(fmt);

    let td = temp_in(dst_dir, ".tmp_compress_")?;
    let td = td.path();
    if let Some(burn) = burn {
        std::fs::copy(&burn.font, td.join("font.ttf"))?;
    }
    let log = td.join("pass");

    // One ffmpeg run. pass_n is 0 for single pass; the first of two passes has no output file.
    let encode = |kbps: i64, out: Option<&Path>, pass_n: u32| -> Result<()> {
        let mut args = src.clone();
        args.extend(video_enc_args(family, vcodec, level, kbps, threads));
        if family == "x265" {
            args.extend(x265_params(threads, pass_n));
        } else if pass_n > 0 {
            args.extend(args!["-pass", pass_n, "-passlogfile", &log]);
        }
        match out {
            // the first pass has to read the audio too: MPEG-TS (.MTS) times start at the first stream in use, so without
            // it the picture could start a frame earlier or later than in the second pass, which x264 can't handle
            None => {
                if a.is_some() {
                    args.extend(args!["-c:a", "copy"]);
                }
                args.extend(args!["-f", "null", NULL_DEVICE]);
            }
            Some(out) => {
                args.extend(audio_args.iter().cloned());
                args.extend(mux.iter().cloned());
                args.extend(args![out]);
            }
        }
        run_ffmpeg(&args, Some(lane), Some(duration), Some(td))
    };

    let mut stats_ready = false;
    let mut tries: Vec<Try> = Vec::new();
    let mut points: Vec<(u64, i64)> = Vec::new();       // (size, kbps), only of the current way of encoding
    let mut kbps = video_kbps;
    let mut max_tries = if family == "svtav1" { 7 } else { 4 };     // its sizes are hard to predict
    let goal_f = goal as f64;

    for attempt in 1.. {
        let out_try = td.join(format!("try{attempt}{}", fmt.ext));
        let tag = format!("Try {attempt}/{max_tries}");

        if two_pass && (!stats_ready || family == "svtav1") {
            lane.stage(&format!("{tag} · pass 1/2"));
            match encode(kbps, None, 1) {
                Ok(()) => stats_ready = true,
                Err(Error::Ffmpeg(_)) => {
                    lane.once("no2pass", "[yellow]2-pass is not supported by this encoder/build, using single pass[/yellow]");
                    two_pass = false;
                }
                Err(e) => return Err(e),
            }
        }

        lane.stage(&format!("{tag}{} · {kbps} kbps", if two_pass { " · pass 2/2" } else { "" }));
        match encode(kbps, Some(&out_try), if two_pass { 2 } else { 0 }) {
            Err(Error::Ffmpeg(_)) if two_pass => {
                lane.once("pass2", "[yellow]The second pass failed, trying again with single pass[/yellow]");
                two_pass = false;
                lane.stage(&format!("{tag} · {kbps} kbps"));
                encode(kbps, Some(&out_try), 0)?;
            }
            other => other?,
        }

        let size = out_try.metadata()?.len();
        tries.push(Try { size, n: attempt, path: out_try });
        points.push((size, kbps));
        if size <= goal && (capped || size as f64 >= goal_f * 0.93) {
            break;                                      // close enough, under the limit
        }
        if let [.., before, _] = points[..] {
            if size < goal && kbps > before.1 && (size as f64) < before.0 as f64 * 1.02 {
                break;                                  // more bitrate changes nothing, the picture is as good as it gets
            }
        }
        if attempt == max_tries {
            if attempt > 4 || tries.iter().any(|t| t.size <= goal) {
                break;
            }
            max_tries = 6;                              // nothing fits yet: two more
        }

        let share = size as f64 / goal_f;
        if two_pass && family == "svtav1" && attempt > 3 && !(share > 0.75 && share < 1.25) {
            // depending on its version, 2-pass SVT-AV1 jumps from far too small to far too big at some bitrate.
            // Single pass follows the bitrate better then
            two_pass = false;
            points.clear();
            kbps = video_kbps;
        } else {
            let new_kbps = next_kbps(&points, goal, audio_bytes).min(max_kbps);
            if new_kbps < 30 || new_kbps == kbps {
                break;
            }
            kbps = new_kbps;
        }
        lane.note(&format!("[dim]  {}: {tag}: {} ({:.0}% of {}), trying again at {kbps} kbps[/dim]", lane.name(), fmt_size(size),
                           share * 100.0, if capped { "the original" } else { "target" }));
    }

    let fits = tries.iter().filter(|t| t.size <= goal).max_by_key(|t| (t.size, t.n));
    let Some(chosen) = fits.or_else(|| tries.iter().min_by_key(|t| (t.size, t.n))) else { return fail("Nothing was encoded") };
    lane.tag(&format!("{:.0}% of target", chosen.size as f64 / target as f64 * 100.0));
    if chosen.size > target {
        lane.note(&format!("[yellow]Could not get under {} (best: {}) - try a bigger target or lower resolution[/yellow]",
                           fmt_size(target), fmt_size(chosen.size)));
    }
    let dst = place(&chosen.path, dst_dir, stem, fmt.ext)?;
    if burn.is_some() {
        copy_file_date(inp, &dst);                      // keep the recording time as the file date
    }
    Ok(dst)
}

// ── audio ──

fn compress_audio(inp: &Path, dst_dir: &Path, stem: &str, o: &Opts, info: &Info, lane: &Lane, trim: Option<Trim>) -> Result<PathBuf> {
    let (fmt, target) = (o.fmt, o.target);
    let duration = match trim {
        Some(t) => t.length,
        None => get_duration(info)?,
    };
    let (codec, lo, hi) = audio_codec(fmt.name);

    let mut kbps = (target as f64 * 8.0 / 1000.0 / duration * 0.97) as i64;
    let Some(a) = audio_stream(info) else { return fail("This file has no audio stream") };
    if let Some(src_kbps) = number(a, "bit_rate").filter(|s| *s != 0.0) {
        kbps = kbps.min(((src_kbps / 1000.0) as i64).max(lo));      // no point going above the source
    }
    kbps = kbps.min(hi).max(lo);

    let mux = if fmt.ext == ".m4a" { args!["-movflags", "+faststart"] } else { Args::new() };
    // libopus refuses the 5.1(side) layout that AC-3 uses, so let ffmpeg rename it to a layout it knows
    let layouts = if codec == "libopus" { "aformat=channel_layouts=mono|stereo|3.0|quad|5.0|5.1|6.1|7.1" } else { "" };
    let af = sound_filter_args(o, a, layouts);
    let td = temp_in(dst_dir, ".tmp_compress_")?;
    let out_try = td.path().join(format!("out{}", fmt.ext));
    let mut size = 0;
    let mut gave_up = true;
    for _ in 0..3 {
        lane.stage(&format!("Encoding · {kbps} kbps"));
        let mut args = input_args(inp, trim);
        args.extend(args!["-map", "0:a:0", "-vn", "-sn"]);
        args.extend(af.iter().cloned());
        args.extend(args!["-c:a", codec, "-b:a", format!("{kbps}k")]);
        args.extend(mux.iter().cloned());
        args.extend(args![&out_try]);
        run_ffmpeg(&args, Some(lane), Some(duration), None)?;
        size = out_try.metadata()?.len();
        if size <= target {
            gave_up = false;
            break;
        }
        let new_kbps = ((kbps as f64 * target as f64 * 0.97 / size as f64) as i64).max(lo);
        if new_kbps >= kbps {                               // already at the codec minimum
            lane.note(&format!("[yellow]Smallest possible is {} - can't reach {}[/yellow]", fmt_size(size), fmt_size(target)));
            gave_up = false;
            break;
        }
        kbps = new_kbps;
    }
    if gave_up {
        lane.note(&format!("[yellow]Could not get under {} (best: {})[/yellow]", fmt_size(target), fmt_size(size)));
    }
    place(&out_try, dst_dir, stem, fmt.ext)
}

// ── images ──

fn compress_image(inp: &Path, dst_dir: &Path, stem: &str, o: &Opts, info: &Info, lane: &Lane) -> Result<PathBuf> {
    let (fmt, level, saturation) = (o.fmt, o.level, o.saturation);
    let target = o.target;
    let mut target_bytes = target;
    let src_size = inp.metadata()?.len();
    if same_format(fmt.name).0.contains(&ext_of(inp).as_str()) && src_size < target {
        target_bytes = src_size;            // same format again: never make it bigger than it was
    }
    let li = level.index();
    let Some(v) = video_stream(info) else { return fail("No picture in this file") };
    let (w, h) = size_of(v);
    let name = fmt.name;
    let alpha = alpha_plane(inp, info);     // None for a picture without see-through parts

    // codec settings: qualities are ordered BEST → WORST
    let (ext, qs): (&str, Vec<u32>) = match name {
        "WebP" => (".webp", (5..=100).rev().step_by(3).collect()),
        "AVIF" => (".avif", (10..64).step_by(2).collect()),
        _ => (".jpg", (2..32).collect()),       // PNG/JPEG → JPEG
    };
    let enc = |q: u32| -> Args {
        match name {
            "WebP" => args!["-c:v", "libwebp", "-quality", q, "-compression_level", [0, 2, 4, 6][li]],
            "AVIF" => args!["-c:v", "libaom-av1", "-still-picture", "1", "-cpu-used", [8, 6, 4, 2][li], "-crf", q, "-b:v", "0",
                            "-pix_fmt", "yuv420p"],
            _ => args!["-c:v", "mjpeg", "-q:v", q, "-pix_fmt", "yuvj420p"],
        }
    };

    // The same for a transparent picture. eq can't handle transparency, hue does the same to the colors. Resizing goes
    // through premultiplied colors, or the invisible color of see-through pixels would show up as a dark edge.
    let alpha_args = |scale: f64, codec_args: Args| -> Args {
        let mut chain: Vec<String> = Vec::new();
        if alpha == Some(Alpha::Separate) {
            chain.push("[0:v:0][0:v:1]alphamerge".into());
        }
        if saturation != 100.0 {
            chain.push("format=yuva444p".into());
            chain.push(format!("hue=s={:.2}", saturation / 100.0));
        }
        if scale != 1.0 {
            chain.extend(["format=gbrap".into(), "premultiply=inplace=1".into(), scale_filter(scale),
                          "unpremultiply=inplace=1".into()]);
        }
        if !chain.is_empty() {
            chain.push("format=rgba".into());
        }
        let graph = if chain.is_empty() { "null".to_string() } else { chain.join(",") };
        if name != "AVIF" {
            let mut a = args!["-filter_complex", format!("{graph}[out]"), "-map", "[out]", "-frames:v", "1"];
            a.extend(codec_args);
            return a;
        }
        let graph = format!("{graph},split[color][full];[full]alphaextract,setparams=range=pc:colorspace=bt709[alpha]");
        let mut a = args!["-filter_complex", graph, "-map", "[color]", "-map", "[alpha]", "-frames:v", "1"];
        a.extend(codec_args);
        a.extend(args!["-pix_fmt:v:1", "gray"]);        // AVIF keeps it as a second picture
        a
    };

    let encode = |scale: f64, codec_args: Args, out: &Path| -> Result<u64> {
        let even = |x: u32| ((x as f64 * scale) as u32 / 2 * 2).max(2);
        let resized = (even(w), even(h)) != (w, h);
        let mut args = args!["-i", inp];
        if alpha.is_some() {
            args.extend(alpha_args(if resized { scale } else { 1.0 }, codec_args));
        } else {
            let mut vf = Vec::new();
            if resized {
                vf.push(scale_filter(scale));
            }
            if saturation != 100.0 {
                vf.push(format!("eq=saturation={:.2}", saturation / 100.0));
            }
            args.extend(args!["-map", "0:v:0", "-frames:v", "1"]);
            if !vf.is_empty() {
                args.extend(args!["-vf", vf.join(",")]);
            }
            args.extend(codec_args);
        }
        args.extend(args![out]);
        run_ffmpeg(&args, None, None, None)?;
        Ok(out.metadata()?.len())
    };

    let td = temp_in(dst_dir, ".tmp_compress_")?;
    let td = td.path();
    let mut n = 0;
    let finish = |path: &Path, final_ext: &str| place(path, dst_dir, stem, final_ext);

    if name == "PNG/JPEG" {                     // lossless first - keep it if it already fits
        lane.stage("Trying lossless PNG");
        let png = td.join("try.png");
        let mut size = encode(1.0, args!["-c:v", "png"], &png)?;
        if size <= (if alpha.is_some() { target } else { target_bytes }) {
            return finish(&png, ".png");
        }
        if alpha.is_some() {                    // JPEG can't be transparent, so make the PNG smaller instead
            let mut fits: Option<(f64, PathBuf)> = None;    // the largest scale that fits
            let (mut too_big, mut scale) = (1.0f64, 1.0f64);        // the smallest that doesn't
            for _ in 0..8 {
                scale *= (target as f64 / size as f64).sqrt() * 0.98;
                let fit = fits.as_ref().map_or(0.0, |f| f.0);
                if !(fit < scale && scale < too_big) {      // sizes don't follow the scale exactly
                    scale = (fit + too_big) / 2.0;
                }
                if w.min(h) as f64 * scale < 2.0 {
                    break;
                }
                n += 1;
                lane.stage(&format!("Transparent PNG · scale {:.0}%", scale * 100.0));
                let out = td.join(format!("try{n}.png"));
                size = encode(scale, args!["-c:v", "png"], &out)?;
                if size > target {
                    too_big = scale;
                    continue;
                }
                fits = Some((scale, out));
                if size as f64 >= target as f64 * 0.9 {
                    break;
                }
            }
            let Some((scale, out)) = fits else { return fail(format!("Could not get the image under {}", fmt_size(target))) };
            lane.note(&format!("[yellow]  {}: resized to {:.0}% to fit {} and stay transparent. WebP or AVIF would keep it larger[/yellow]",
                               lane.name(), scale * 100.0, fmt_size(target)));
            return finish(&out, ".png");
        }
    }

    let mut scale = 1.0f64;
    for round in 1..8 {
        let (mut lo_i, mut hi_i) = (0i64, qs.len() as i64 - 1);
        let mut best: Option<(PathBuf, i64)> = None;
        let mut smallest = u64::MAX;
        while lo_i <= hi_i {
            let mid = (lo_i + hi_i) / 2;
            n += 1;
            lane.stage(&format!("Round {round} · scale {:.0}% · quality step {}/{}", scale * 100.0, mid + 1, qs.len()));
            let out_try = td.join(format!("try{n}{ext}"));
            let size = encode(scale, enc(qs[mid as usize]), &out_try)?;
            smallest = smallest.min(size);
            if size <= target_bytes {
                best = Some((out_try, mid));
                hi_i = mid - 1;                 // fits → try better quality
            } else {
                lo_i = mid + 1;
            }
        }
        if let Some((best, best_i)) = best {
            if scale < 0.999 {
                lane.note(&format!("[yellow]Image was resized to {:.0}% to fit {}[/yellow]", scale * 100.0, fmt_size(target)));
            }
            if best_i as f64 >= qs.len() as f64 * 0.8 {
                lane.note("[yellow]Quality is very low to fit this target, result may look degraded[/yellow]");
            }
            return finish(&best, ext);
        }
        scale *= ((target_bytes as f64 / smallest as f64).sqrt() * 0.95).min(0.9).max(0.3);     // nothing fit → shrink
    }

    fail(format!("Could not get the image under {}", fmt_size(target)))
}

/// Only the trimmed part, without a size limit. Sound is copied as it is. Video has to be encoded again to start on
/// exactly the chosen frame (a copy can only start at a keyframe), so that is done in very high quality.
pub fn save_part(path: &Path, dest: &Path, info: &Info, lane: &Lane, trim: Trim) -> Result<PathBuf> {
    let (v, a, stem) = (video_stream(info), audio_stream(info), stem_of(path) + "_trimmed");
    let (ext, args) = match v {
        None => {
            let ext = ext_of(path);
            // FLAC is just as lossless encoded again, and a copy would still claim the old length
            let codec = if ext == ".flac" { "flac" } else { "copy" };
            (ext, args!["-map", "0:a:0", "-c", codec])
        }
        Some(v) => {
            let (mut filters, mut color) = (Vec::new(), Args::new());
            if is_interlaced(path, v) {
                filters.push("bwdif=mode=send_frame:parity=auto:deint=interlaced".to_string());
                lane.tag("deinterlaced");
            }
            if hdr_name(v).is_some() && has_filter("zscale") && has_filter("tonemap") {
                filters.extend(tonemap_filters(v));
                color = bt709_args();
                lane.tag("HDR to normal color");
            }
            filters.push("scale='trunc(iw/2)*2':'trunc(ih/2)*2'".into());       // H.264 needs even sizes
            let mut args = args!["-map", "0:v:0", "-vf", filters.join(","), "-c:v", "libx264", "-crf", "17", "-preset", "fast",
                                 "-pix_fmt", "yuv420p"];
            args.extend(color);
            args.extend(args!["-movflags", "+faststart"]);
            if let Some(a) = a {
                args.extend(args!["-map", "0:a:0", "-c:a", "aac", "-b:a", "256k", "-ac", channels(a).to_string()]);
            }
            (".mp4".to_string(), args)
        }
    };
    let td = temp_in(dest, ".tmp_trim_")?;
    let out = td.path().join(format!("out{ext}"));
    lane.stage("saving the part");
    let mut all = input_args(path, Some(trim));
    all.extend(args);
    all.extend(args!["-dn", &out]);
    run_ffmpeg(&all, Some(lane), Some(trim.length), None)?;
    place(&out, dest, &stem, &ext)
}

#[allow(clippy::too_many_arguments)]
pub fn compress_one(path: &Path, dest: &Path, o: &Opts, info: &Info, lane: &Lane, burn: Option<&Burn>, threads: Option<usize>, trim: Option<Trim>) -> Result<PathBuf> {
    let stem = stem_of(path) + "_compressed";
    match o.fmt.kind {
        Kind::Audio => return compress_audio(path, dest, &stem, o, info, lane, trim),
        Kind::Image => return compress_image(path, dest, &stem, o, info, lane),
        Kind::Video => {}
    }
    if already_fits(path, info, o, burn, trim) == Some(Fits::Rewrap) {
        if let Some(dst) = rewrap(path, dest, &stem, o, info, lane)? {
            return Ok(dst);
        }
    }
    match compress_video(path, dest, &stem, o, info, lane, burn, threads, trim) {
        Err(Error::Ffmpeg(_)) if o.encoder != Encoder::Cpu && o.fmt.gpu.is_some() => {
            lane.once("gpu", "[yellow]The GPU encoder failed (too many at once, or a video it can't take), \
                              using the CPU for that[/yellow]");
            let cpu = Opts { encoder: Encoder::Cpu, ..o.clone() };
            compress_video(path, dest, &stem, &cpu, info, lane, burn, threads, trim)
        }
        other => other,
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::{convert_one, AudioMode, Container, ConvertOpts};
    use crate::media::get_media_info;
    use crate::progress::Ui;
    use serde_json::json;
    use std::process::Command;

    fn r(n: u64, d: u64) -> Rate {
        Rate::new(n, d).unwrap()
    }

    #[test]
    fn scales() {
        for (w, h, out) in [(1920.0, 1080.0, (1280, 720)), (1080.0, 1920.0, (720, 1280)), (640.0, 360.0, (640, 360)),
                            (3840.0, 2160.0, (1280, 720))] {
            let f = fixed_scale(Resolution::Short(720), w, h).unwrap();
            assert_eq!(((w * f) as u32 / 2 * 2, (h * f) as u32 / 2 * 2), out);
        }
        assert_eq!(fixed_scale(Resolution::Auto, 1920.0, 1080.0), None);
        assert_eq!(fixed_scale(Resolution::Original, 1920.0, 1080.0), Some(1.0));
        assert_eq!(scale_filter(1.0), "scale=w='max(2,trunc(iw*1.0/2)*2)':h='max(2,trunc(ih*1.0/2)*2)':flags=lanczos");
    }

    #[test]
    fn frame_rate_choices() {
        let auto = |src, kbps| pick_fps(src, Fps::Auto, kbps, 1920.0, 1080.0, "x264");
        assert_eq!(auto(Rate::whole(60), 20_000.0), (Rate::whole(60), String::new()));
        assert_eq!(auto(Rate::whole(60), 1_500.0), (Rate::whole(30), "60 -> 30 fps".into()));
        assert_eq!(auto(r(60000, 1001), 1_500.0), (r(30000, 1001), "59.9401 -> 29.97 fps".into()));
        assert_eq!(pick_fps(Rate::whole(30), Fps::Rate(Rate::whole(60)), 9_000.0, 1920.0, 1080.0, "x264"),
                   (Rate::whole(30), "kept 30 fps (source is lower)".into()));
    }

    #[test]
    fn soundtrack_grows_with_the_budget() {
        let a = json!({"bit_rate": "320000"});
        assert_eq!([200.0, 1100.0, 3500.0, 50_000.0].map(|b| soundtrack_kbps(Some(&a), "aac", b)), [32, 128, 210, 256]);
        assert_eq!(soundtrack_kbps(Some(&a), "libopus", 50_000.0), 192);
        assert_eq!(soundtrack_kbps(Some(&json!({"bit_rate": "96000"})), "aac", 50_000.0), 128);
        assert_eq!(soundtrack_kbps(None, "aac", 50_000.0), 0);
    }

    #[test]
    fn gpu_arguments() {
        for family in ["h264_nvenc", "hevc_amf", "av1_qsv"] {
            let a = video_enc_args(family, family, Level::Normal, 5000, None);
            assert_eq!(a[1], family);
            assert!(a.contains(&"5000k".into()));
            assert_eq!(a.contains(&"-maxrate".into()), !family.ends_with("nvenc"));
        }
    }

    // ── real encodes of tiny clips ──

    fn ff(dir: &Path, args: &str, out: &str) -> PathBuf {
        let out = dir.join(out);
        let done = Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .args(args.split_whitespace()).arg(&out).current_dir(dir).status().unwrap();
        assert!(done.success());
        out
    }

    fn clip(dir: &Path) -> PathBuf {
        ff(dir, "-f lavfi -i testsrc2=s=320x240:r=30:d=2,noise=alls=25:allf=t -f lavfi -i sine=f=440:d=2 -ac 2 -c:v libx264 \
                 -preset ultrafast -pix_fmt yuv420p -crf 18 -c:a aac -b:a 128k", "big.mp4")
    }

    fn opts(fmt: &str, target: u64) -> Opts {
        Opts { target, fmt: format_named(fmt).unwrap(), level: Level::Fastest, encoder: Encoder::Cpu, two_pass: false,
               resolution: Resolution::Auto, fps: Fps::Original, saturation: 100.0, sound: Sound::Keep }
    }

    fn run(path: &Path, o: &Opts, trim: Option<Trim>) -> PathBuf {
        let dest = path.parent().unwrap().join("out");
        std::fs::create_dir_all(&dest).unwrap();
        let out = compress_one(path, &dest, o, &get_media_info(path).unwrap(), &Ui::new(1, 1).lane(0), None, None, trim).unwrap();
        assert!(!std::fs::read_dir(&dest).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".tmp_")));
        out
    }

    fn probe(path: &Path) -> (Info, u64) {
        (get_media_info(path).unwrap(), path.metadata().unwrap().len())
    }

    #[test]
    fn every_video_format_fits_in_two_passes() {
        let dir = tempfile::tempdir().unwrap();
        let src = clip(dir.path());
        for (fmt, codec) in [("MP4", "h264"), ("HEVC MP4", "hevc"), ("WebM", "vp9"), ("AV1 MKV", "av1")] {
            let out = run(&src, &Opts { two_pass: true, ..opts(fmt, 150_000) }, None);
            let (info, size) = probe(&out);
            assert_eq!(text(video_stream(&info).unwrap(), "codec_name"), codec);
            assert!(size > 80_000 && size <= 150_000, "{fmt}: {size}");
            assert!((get_duration(&info).unwrap() - 2.0).abs() < 0.2);
        }
    }

    #[test]
    fn trim_mute_and_a_chosen_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let src = clip(dir.path());
        let o = Opts { sound: Sound::Mute, resolution: Resolution::Short(120), fps: Fps::Rate(Rate::whole(15)), ..opts("MP4", 100_000) };
        let out = run(&src, &o, Some(Trim { start: 0.5, length: 1.0 }));
        let (info, size) = probe(&out);
        assert!(audio_stream(&info).is_none() && size <= 100_000);
        assert_eq!(size_of(video_stream(&info).unwrap()), (160, 120));
        assert!((get_duration(&info).unwrap() - 1.0).abs() < 0.15);

        let part = save_part(&src, dir.path(), &get_media_info(&src).unwrap(), &Ui::new(1, 1).lane(0),
                             Trim { start: 1.0, length: 0.5 }).unwrap();
        assert!(part.ends_with("big_trimmed.mp4"));
        assert!((get_duration(&probe(&part).0).unwrap() - 0.5).abs() < 0.15);
    }

    #[test]
    fn a_file_that_fits_is_only_rewrapped() {
        let dir = tempfile::tempdir().unwrap();
        clip(dir.path());
        let mkv = ff(dir.path(), "-i big.mp4 -c copy", "big.mkv");
        let o = opts("MP4", 10 * crate::common::MIB);
        let info = get_media_info(&mkv).unwrap();
        assert_eq!(already_fits(&mkv, &info, &o, None, None), Some(Fits::Rewrap));
        assert_eq!(already_fits(&dir.path().join("big.mp4"), &info, &o, None, None), Some(Fits::Keep));
        let out = run(&mkv, &Opts { sound: Sound::Mute, ..o }, None);
        let (info, _) = probe(&out);
        assert!(out.ends_with("big_compressed.mp4") && audio_stream(&info).is_none());
        assert_eq!(text(video_stream(&info).unwrap(), "codec_name"), "h264");
    }

    #[test]
    fn audio_fits() {
        let dir = tempfile::tempdir().unwrap();
        let song = ff(dir.path(), "-f lavfi -i anoisesrc=d=8:c=pink -ac 2", "song.wav");
        for fmt in ["MP3", "M4A", "OGG"] {
            let out = run(&song, &Opts { sound: Sound::Even, ..opts(fmt, 80_000) }, None);
            assert!(probe(&out).1 <= 80_000, "{fmt}");
        }
    }

    #[test]
    fn photos_fit_in_three_formats() {
        let dir = tempfile::tempdir().unwrap();
        let photo = ff(dir.path(), "-f lavfi -i testsrc2=s=800x600,noise=alls=60 -frames:v 1", "photo.png");
        for (fmt, ext) in [("PNG/JPEG", ".jpg"), ("WebP", ".webp"), ("AVIF", ".avif")] {
            let out = run(&photo, &opts(fmt, 100_000), None);
            assert_eq!(ext_of(&out), ext);
            assert!(probe(&out).1 <= 100_000, "{fmt}");
        }
    }

    #[test]
    fn a_transparent_picture_stays_transparent() {
        let dir = tempfile::tempdir().unwrap();
        let cutout = ff(dir.path(), "-f lavfi -i testsrc2=s=600x400,noise=alls=40,format=rgba,geq=r='r(X,Y)':g='g(X,Y)':b='b(X,Y)'\
                                     :a='255*lt(hypot(X-300,Y-200),150)' -frames:v 1", "cutout.png");
        for fmt in ["PNG/JPEG", "WebP", "AVIF"] {
            let out = run(&cutout, &Opts { saturation: 140.0, ..opts(fmt, 60_000) }, None);
            let (info, size) = probe(&out);
            assert!(size <= 60_000, "{fmt}: {size}");
            if fmt == "AVIF" {
                assert!(std::fs::read(&out).unwrap().windows(15).any(|w| w == b"auxiliary:alpha"));
            } else {
                assert_eq!(alpha_plane(&out, &info), Some(Alpha::Inside), "{fmt}");
            }
        }
    }

    #[test]
    fn convert_with_verify() {
        let dir = tempfile::tempdir().unwrap();
        let src = clip(dir.path());
        let lane = Ui::new(1, 1).lane(0);
        let c = ConvertOpts { container: Container::Mkv, audio: AudioMode::Keep, verify: true };
        let mkv = convert_one(&src, dir.path(), &c, &get_media_info(&src).unwrap(), &lane).unwrap();
        assert!(mkv.ends_with("big.mkv"));
        let c = ConvertOpts { container: Container::Mp4, ..c };
        let mp4 = convert_one(&mkv, dir.path(), &c, &get_media_info(&mkv).unwrap(), &lane).unwrap();
        assert!(mp4.ends_with("big_1.mp4"));
    }

    #[test]
    fn the_date_is_burned_in() {
        let dir = tempfile::tempdir().unwrap();
        let src = clip(dir.path());
        let font = PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf");
        if !font.is_file() {
            return;
        }
        let burn = Burn { offset: 1_781_888_492.4, font, duration: 2.0 };
        let q = crate::avchd::BurnQuality { crf: 30, preset: "veryfast".into(), audio: AudioMode::Keep };
        let info = get_media_info(&src).unwrap();
        let lane = Ui::new(1, 1).lane(0);
        let out = crate::avchd::burn_quality(&src, dir.path(), "dated", &info, &burn, &q, &lane, Some(2)).unwrap();
        assert!(out.ends_with("dated.mp4"));
        let out = compress_one(&src, dir.path(), &opts("MP4", 100_000), &info, &lane, Some(&burn), None, None).unwrap();
        assert!(probe(&out).1 <= 100_000);
    }

    #[test]
    fn the_next_bitrate() {
        assert_eq!(next_kbps(&[(2_000_000, 1000)], 1_000_000, 0.0), 487);                           // in proportion
        assert_eq!(next_kbps(&[(500_000, 1000), (1_500_000, 2000)], 1_000_000, 0.0), 1475);         // in between
        // a VP9 that hardly gets smaller needs a bigger step than the 14% in proportion
        assert_eq!(next_kbps(&[(1_130_000, 1900), (1_090_000, 1550)], 1_000_000, 0.0), 1046);
    }
}
