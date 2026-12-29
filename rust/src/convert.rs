//! Lossless convert: put the same video in another container, with optional verification.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::args;
use crate::common::{copy_file_date, save_config, stem_of, unique_path, Config};
use crate::console::escape;
use crate::ffmpeg::{run_ffmpeg, Args};
use crate::media::{get_duration, streams, text, video_stream, Info};
use crate::progress::Lane;
use crate::prompts::{choice, select_back, Choice};
use crate::types::{fail, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container { Mp4, Mkv }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioMode { Keep, Aac }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConvertOpts { pub container: Container, pub audio: AudioMode, pub verify: bool }

impl Container {
    /// The name in config.json and on the command line, also the extension without the dot.
    pub fn name(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Mkv => "mkv",
        }
    }

    pub fn parse(text: &str) -> Option<Container> {
        [Container::Mp4, Container::Mkv].into_iter().find(|c| c.name() == text)
    }
}

impl AudioMode {
    pub fn name(self) -> &'static str {
        match self {
            AudioMode::Keep => "keep",
            AudioMode::Aac => "aac",
        }
    }

    pub fn parse(text: &str) -> Option<AudioMode> {
        [AudioMode::Keep, AudioMode::Aac].into_iter().find(|a| a.name() == text)
    }
}

// what an MP4 can hold without re-encoding
const MP4_VIDEO_OK: &[&str] = &["h264", "hevc", "av1", "mpeg4", "vp9"];
const MP4_AUDIO_COPY: &[&str] = &["aac", "ac3", "eac3", "mp3", "alac"];

/// Move a finished file from the temporary folder to a free name in `dst_dir`.
pub fn place(out: &Path, dst_dir: &Path, stem: &str, ext: &str) -> Result<PathBuf> {
    let dst = unique_path(dst_dir, stem, ext)?;
    if let Err(e) = std::fs::rename(out, &dst) {
        let _ = std::fs::remove_file(&dst);         // the empty file that reserved the name
        return Err(e.into());
    }
    Ok(dst)
}

/// A temporary folder inside the output folder, so the result can be moved out of it in one step.
pub fn temp_in(dir: &Path, prefix: &str) -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new().prefix(prefix).tempdir_in(dir)?)
}

/// The codec names of all audio streams.
pub fn audio_codecs(info: &Info) -> Vec<&str> {
    streams(info, "audio").into_iter().map(|a| text(a, "codec_name")).collect()
}

/// Per-stream audio args that never lose anything unless AAC was asked for.
/// Returns (args, lossy, first codec MP4 can't hold or None).
pub fn plan_audio<'a>(acodecs: &[&'a str], container: Container, audio_mode: AudioMode) -> (Args, bool, Option<&'a str>) {
    let (mut a, mut lossy, mut bad) = (Args::new(), false, None);
    let mp4 = container == Container::Mp4;
    for (i, &c) in acodecs.iter().enumerate() {
        if mp4 && audio_mode == AudioMode::Aac && c != "aac" {
            a.extend(args![format!("-c:a:{i}"), "aac", format!("-b:a:{i}"), "256k"]);
            lossy = true;
        } else if c.starts_with("pcm") {        // LPCM (some Sony models) can't be copied as is, so store it losslessly
            a.extend(args![format!("-c:a:{i}"), if mp4 { "alac" } else { "flac" }]);
        } else {
            if mp4 && !MP4_AUDIO_COPY.contains(&c) {
                bad = bad.or(Some(c).filter(|c| !c.is_empty()));
            }
            a.extend(args![format!("-c:a:{i}"), "copy"]);
        }
    }
    (a, lossy, bad)
}

/// creation_time from the file date, when the container has none (AVCHD never does).
pub fn creation_meta(info: &Info, path: &Path) -> Result<Args> {
    let has = info["format"]["tags"].as_object().is_some_and(|t| t.keys().any(|k| k.to_lowercase() == "creation_time"));
    if has {
        return Ok(Args::new());
    }
    let modified: DateTime<Utc> = path.metadata()?.modified()?.into();
    let stamp = modified.format("%Y-%m-%dT%H:%M:%S.000000Z");
    Ok(args!["-metadata", format!("creation_time={stamp}")])
}

/// Hashes of the fully decoded video stream and the first `n_audio` audio streams, independent of container,
/// timestamps and packet layout. The file is read once for all of them. murmur3 (128 bit) because the raw video
/// is gigabytes and a slow hash like MD5 takes longer than decoding it.
fn stream_hashes(path: &Path, n_audio: usize, tmp: &Path, lane: &Lane, duration: f64) -> Result<Vec<String>> {
    let outs: Vec<PathBuf> = (0..1 + n_audio).map(|k| tmp.join(format!("hash_{k}.txt"))).collect();
    // skip_manual: MP4 marks a few padding samples at the end of the audio and MKV doesn't, so decode them in both
    let mut a = args!["-flags2", "+skip_manual", "-i", path, "-map", "0:v:0", "-c:v", "rawvideo", "-fps_mode", "passthrough",
                      "-f", "hash", "-hash", "murmur3", &outs[0]];
    for k in 0..n_audio {
        a.extend(args!["-map", format!("0:a:{k}"), "-af", "aformat=sample_fmts=s32", "-c:a", "pcm_s32le",
                       "-f", "hash", "-hash", "murmur3", &outs[k + 1]]);
    }
    run_ffmpeg(&a, Some(lane), Some(duration), None)?;
    outs.iter().map(|o| Ok(std::fs::read_to_string(o)?.trim().to_string())).collect()
}

/// Re-wrap video and audio into a new container. Video is never re-encoded.
pub fn convert_one(path: &Path, dest: &Path, c: &ConvertOpts, info: &Info, lane: &Lane) -> Result<PathBuf> {
    let Some(v) = video_stream(info) else { return fail("No video stream in this file") };
    let acodecs = audio_codecs(info);
    let vcodec = text(v, "codec_name");
    let duration = get_duration(info)?;

    let mut container = c.container;
    if container == Container::Mp4 && !MP4_VIDEO_OK.contains(&vcodec) {
        let what = if vcodec.is_empty() { "This video codec" } else { vcodec };
        lane.note(&format!("[yellow]  {} can't go into MP4 cleanly, using MKV for this file[/yellow]", escape(what)));
        container = Container::Mkv;
    }
    let (mut a_args, mut lossy_audio, bad) = plan_audio(&acodecs, container, c.audio);
    if let Some(bad) = bad {
        lane.note(&format!("[yellow]  {} audio can't go into MP4 losslessly, using MKV for this file[/yellow]", escape(bad)));
        container = Container::Mkv;
        (a_args, lossy_audio, _) = plan_audio(&acodecs, container, c.audio);
    }
    let ext = format!(".{}", container.name());

    let subs = streams(info, "subtitle");
    let mut sub_args = Args::new();
    if container == Container::Mkv && !subs.is_empty() {
        sub_args = args!["-map", "0:s?", "-c:s", "copy"];
        for (k, sub) in subs.iter().enumerate() {
            if text(sub, "codec_name") == "mov_text" {      // MP4's own text subtitles, MKV wants them as SRT
                sub_args.extend(args![format!("-c:s:{k}"), "srt"]);
            }
        }
    } else if subs.iter().any(|s| text(s, "codec_name") != "hdmv_pgs_subtitle") {
        lane.once("subs", "[dim]Note: subtitles are left out of the MP4, convert to MKV to keep them[/dim]");
    } else if !subs.is_empty() {
        lane.once("pgs", "[dim]Note: the camera's on-screen date track can't go into MP4, use the date burn-in option to keep the date visible[/dim]");
    }

    let mut extra = creation_meta(info, path)?;     // AVCHD files carry no date in the container, keep the recording time
    if container == Container::Mp4 && vcodec == "hevc" {
        extra.extend(args!["-tag:v", "hvc1"]);
    }

    let td = temp_in(dest, ".tmp_convert_")?;
    let out_try = td.path().join(format!("out{ext}"));
    lane.stage(&format!("Converting to {}", container.name().to_uppercase()));
    let mut a = args!["-i", path, "-map", "0:v:0", "-map", "0:a?"];
    a.extend(sub_args);
    a.extend(args!["-dn", "-c:v", "copy"]);
    a.extend(a_args);
    a.extend(extra);
    a.extend(args![&out_try]);
    run_ffmpeg(&a, Some(lane), Some(duration), None)?;

    if c.verify {
        let n_audio = if lossy_audio { 0 } else { acodecs.len() };
        lane.stage("Verifying: reading the original");
        let before = stream_hashes(path, n_audio, td.path(), lane, duration)?;
        lane.stage("Verifying: reading the result");
        let after = stream_hashes(&out_try, n_audio, td.path(), lane, duration)?;
        for (k, (a, b)) in before.iter().zip(&after).enumerate() {
            if a != b {
                let what = if k > 0 { format!("audio track {k}") } else { "the converted video".into() };
                return fail(format!("Verification failed: {what} differs from the original (original is untouched)"));
            }
        }
        lane.tag(if lossy_audio { "video verified, audio converted by choice" } else { "verified identical" });
    }

    let dst = place(&out_try, dest, &stem_of(path), &ext)?;
    copy_file_date(path, &dst);                     // keep the file's date
    Ok(dst)
}

/// What Python's bool() makes of a value in config.json.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Container, audio handling and verification. Any question can go back to the previous one.
pub fn ask_convert_options(config: &mut Config) -> Result<ConvertOpts> {
    let saved = |config: &Config, key: &str, default: &str| config.get(key).map_or(Some(default), Value::as_str).map(str::to_string);
    let (mut container, mut audio, mut verify): (Option<Container>, Option<AudioMode>, Option<bool>) = (None, None, None);
    let (mut i, mut forward) = (0i32, true);
    while (0..3).contains(&i) {
        let back_ok = i > 0;
        match i {
            0 => {
                let default = container.or_else(|| saved(config, "convert_container", "mp4").and_then(|s| Container::parse(&s)));
                let choices: Vec<Choice<Container>> = vec![
                    choice("MP4  -  plays almost everywhere", Container::Mp4),
                    choice("MKV  -  keeps every stream exactly as recorded", Container::Mkv),
                ];
                let Some(val) = select_back("Convert to", choices, back_ok, default.as_ref())? else {
                    (forward, i) = (false, i - 1);
                    continue;
                };
                container = Some(val);
            }
            1 => {
                if container != Some(Container::Mp4) {
                    audio = Some(AudioMode::Keep);
                    i += if forward { 1 } else { -1 };
                    continue;
                }
                let default = audio.or_else(|| saved(config, "convert_audio", "keep").and_then(|s| AudioMode::parse(&s)));
                let choices = vec![
                    choice("Keep original audio (lossless)", AudioMode::Keep),
                    choice("Convert to AAC 256 kbps (plays on more devices, tiny quality change)", AudioMode::Aac),
                ];
                let Some(val) = select_back("Audio", choices, back_ok, default.as_ref())? else {
                    (forward, i) = (false, i - 1);
                    continue;
                };
                audio = Some(val);
            }
            _ => {
                let default = verify.unwrap_or_else(|| config.get("verify").map_or(true, truthy));
                let choices = vec![choice("Yes", true), choice("No", false)];
                let Some(val) = select_back("Verify each file is identical to the original? (decodes both, slower)",
                                            choices, back_ok, Some(&default))? else {
                    (forward, i) = (false, i - 1);
                    continue;
                };
                verify = Some(val);
            }
        }
        forward = true;
        i += 1;
    }
    // the first question has no Back, so the loop only ends with every answer given
    let c = ConvertOpts {
        container: container.unwrap_or(Container::Mp4),
        audio: audio.unwrap_or(AudioMode::Keep),
        verify: verify.unwrap_or(true),
    };
    config.insert("convert_container".into(), c.container.name().into());
    config.insert("convert_audio".into(), c.audio.name().into());
    config.insert("verify".into(), c.verify.into());
    save_config(config);
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_is_only_lost_when_asked() {
        let (a, lossy, bad) = plan_audio(&["aac", "pcm_s16le", "vorbis"], Container::Mp4, AudioMode::Keep);
        assert_eq!(a, args!["-c:a:0", "copy", "-c:a:1", "alac", "-c:a:2", "copy"]);
        assert_eq!((lossy, bad), (false, Some("vorbis")));
        let (a, lossy, bad) = plan_audio(&["aac", "ac3"], Container::Mp4, AudioMode::Aac);
        assert_eq!(a, args!["-c:a:0", "copy", "-c:a:1", "aac", "-b:a:1", "256k"]);
        assert_eq!((lossy, bad), (true, None));
        assert_eq!(plan_audio(&["pcm_s16be"], Container::Mkv, AudioMode::Aac).0, args!["-c:a:0", "flac"]);
    }
}
