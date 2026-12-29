//! The compress settings: asking for them, remembering the last ones, presets, and trimming.

use std::path::Path;

use serde_json::{json, Value};

use crate::common::{fmt_size, fmt_time, parse_size, parse_time, save_config, short_number, Config, MIB};
use crate::compress::{allowed_formats, format_named};
use crate::console::{self, escape, kv};
use crate::ffmpeg::gpu_encoders;
use crate::media::{number, Info};
use crate::prompts::{choice, select_back, text_back, Choice};
use crate::trim::{screen_works, trim_screen};
use crate::types::{Encoder, Fps, Kind, Level, Opts, Rate, Resolution, Result, Sound, Trim};

const fn ntsc(n: u64) -> Rate {
    Rate { num: n, den: 1001 }
}

const FPS_CHOICES: [(&str, Fps); 10] = [
    ("Keep original", Fps::Original),
    ("Adaptive (ratecap picks based on the target size)", Fps::Auto),
    ("60 fps", Fps::Rate(Rate::whole(60))),
    ("59.94 fps (NTSC)", Fps::Rate(ntsc(60000))),
    ("50 fps (PAL)", Fps::Rate(Rate::whole(50))),
    ("30 fps", Fps::Rate(Rate::whole(30))),
    ("29.97 fps (NTSC)", Fps::Rate(ntsc(30000))),
    ("25 fps (PAL)", Fps::Rate(Rate::whole(25))),
    ("24 fps (film)", Fps::Rate(Rate::whole(24))),
    ("23.976 fps (NTSC film)", Fps::Rate(ntsc(24000))),
];

const RESOLUTION_CHOICES: [(&str, Resolution); 8] = [
    ("Automatic (ratecap picks based on the target size)", Resolution::Auto),
    ("Keep original", Resolution::Original),
    ("2160p (4K)", Resolution::Short(2160)),
    ("1440p", Resolution::Short(1440)),
    ("1080p", Resolution::Short(1080)),
    ("720p", Resolution::Short(720)),
    ("480p", Resolution::Short(480)),
    ("360p", Resolution::Short(360)),
];

const SOUND_CHOICES: [(&str, Sound); 3] = [
    ("Keep as it is", Sound::Keep),
    ("Even out the volume (quiet parts louder, loud parts softer)", Sound::Even),
    ("Mute (no sound)", Sound::Mute),
];

const IMAGE_SIZES: [(&str, u64); 6] = [("200 KB", 200_000), ("500 KB   ← good for web pages", 500_000), ("1 MiB", MIB),
                                       ("2 MiB", 2 * MIB), ("5 MiB", 5 * MIB), ("10 MiB", 10 * MIB)];
const OTHER_SIZES: [(&str, u64); 8] = [
    ("1 MiB", MIB), ("8 MiB", 8 * MIB), ("10 MiB   ← most popular for short clips", 10 * MIB), ("20 MiB", 20 * MIB),
    ("25 MiB", 25 * MIB), ("50 MiB   ← good balance", 50 * MIB), ("100 MiB  ← high quality longer content", 100 * MIB),
    ("500 MiB", 500 * MIB)];

const BUILTIN_PRESETS: [(&str, Kind, u64, &str, Level); 8] = [
    ("Quick share", Kind::Video, 10 * MIB, "MP4", Level::Fast),
    ("Balanced", Kind::Video, 25 * MIB, "MP4", Level::Normal),
    ("High quality", Kind::Video, 100 * MIB, "MP4", Level::Normal),
    ("Space saver", Kind::Video, 25 * MIB, "AV1 MKV", Level::Normal),
    ("Quick share", Kind::Audio, 8 * MIB, "M4A", Level::Normal),
    ("High quality", Kind::Audio, 25 * MIB, "M4A", Level::Normal),
    ("Web page", Kind::Image, 500_000, "WebP", Level::Normal),
    ("Quick share", Kind::Image, MIB, "PNG/JPEG", Level::Normal),
];

/// Settings with nothing special about them. None if there is no such format.
pub fn plain_opts(target: u64, format: &str, level: Level) -> Option<Opts> {
    Some(Opts {
        target, fmt: format_named(format)?, level, encoder: Encoder::Cpu, two_pass: true, resolution: Resolution::Auto,
        fps: Fps::Original, saturation: 100.0, sound: Sound::Keep,
    })
}

// ── settings as plain data (config.json: the last ones used per kind of input, and saved presets) ──

fn opts_to_saved(o: &Opts) -> Config {
    let resolution = match o.resolution {
        Resolution::Auto => json!("auto"),
        Resolution::Original => json!("original"),
        Resolution::Short(n) => json!(n),
    };
    let fps = match o.fps {
        Fps::Original => "original".to_string(),
        Fps::Auto => "auto".to_string(),
        Fps::Rate(r) => r.to_string(),
    };
    let mut saved = Config::new();
    for (key, value) in [
        ("target", json!(o.target)), ("format", json!(o.fmt.name)), ("level", json!(o.level.name())),
        ("encoder", json!(o.encoder.name())), ("two_pass", json!(o.two_pass)), ("resolution", resolution), ("fps", json!(fps)),
        ("saturation", json!(o.saturation)), ("sound", json!(o.sound.name()))] {
        saved.insert(key.into(), value);
    }
    saved
}

/// "auto", "original" or the short side in pixels ("720p", "720", "4k"). None if it isn't one of those.
pub fn parse_resolution(text: &str) -> Option<Resolution> {
    let text = text.trim().to_lowercase();
    let digits = match text.as_str() {
        "auto" => return Some(Resolution::Auto),
        "original" => return Some(Resolution::Original),
        "4k" => "2160",
        "2k" => "1440",
        other => other.strip_suffix('p').unwrap_or(other),
    };
    let ok = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    digits.parse().ok().filter(|n| ok && (144..=4320).contains(n)).map(Resolution::Short)
}

/// "original", "auto" or an exact rate ("30", "29.97", "30000/1001"). None if it isn't one of those.
pub fn parse_fps(text: &str) -> Option<Fps> {
    let text = text.trim().to_lowercase();
    match text.as_str() {
        "original" => return Some(Fps::Original),
        "auto" => return Some(Fps::Auto),
        _ => {}
    }
    let rate = match text.split_once('/') {
        Some((n, d)) => Rate::new(n.trim().parse().ok()?, d.trim().parse().ok()?)?,
        None => {
            let x: f64 = text.parse().ok()?;
            for (_, known) in FPS_CHOICES {
                if matches!(known, Fps::Rate(r) if (r.f64() - x).abs() < 0.006) {      // 29.97 means 30000/1001
                    return Some(known);
                }
            }
            Rate::from_f64(x)?
        }
    };
    (rate >= Rate::whole(1) && rate <= Rate::whole(240)).then_some(Fps::Rate(rate))
}

/// Compress options from saved ones, or None when they don't suit this kind of input (or config.json was edited into
/// something that makes no sense).
fn saved_to_opts(s: &Value, kind: Kind, has_audio: bool) -> Option<Opts> {
    // a setting that an older version didn't save yet has its default
    let word = |key: &str, default: &str| match &s[key] {
        Value::Null => default.to_string(),
        Value::String(x) => x.clone(),
        other => other.to_string(),
    };
    let fmt = format_named(s["format"].as_str()?).filter(|f| allowed_formats(kind, has_audio).contains(f))?;
    let saturation = if s["saturation"].is_null() { 100.0 } else { number(s, "saturation")? };
    let sound = Sound::parse(&word("sound", "keep"))?;
    Some(Opts {
        target: s["target"].as_u64().filter(|t| *t >= 1000)?,
        fmt,
        level: Level::parse(s["level"].as_str()?)?,
        encoder: Encoder::parse(&word("encoder", "cpu")).filter(|_| fmt.gpu.is_some()).unwrap_or(Encoder::Cpu),
        two_pass: s["two_pass"].as_bool().unwrap_or(true),
        resolution: parse_resolution(&word("resolution", "auto"))?,
        fps: parse_fps(&word("fps", "original"))?,
        saturation: Some(saturation).filter(|x| (0.0..=200.0).contains(x))?,
        sound: if sound == Sound::Mute && fmt.kind != Kind::Video { Sound::Keep } else { sound },
    })
}

/// The same options, moved to the CPU if they ask for a GPU this computer doesn't have.
pub fn check_encoder(mut o: Opts) -> Opts {
    if o.encoder != Encoder::Cpu && !gpu_encoders(o.fmt.gpu).contains(&o.encoder) {
        console::print(&format!("[yellow]{} can't encode {} on this computer, using the CPU[/yellow]", o.encoder.label(), o.fmt.name));
        o.encoder = Encoder::Cpu;
    }
    o
}

fn remember(config: &mut Config, kind: Kind, o: &Opts) {
    let mut last = config.get("last").and_then(Value::as_object).cloned().unwrap_or_default();
    last.insert(kind.name().into(), opts_to_saved(o).into());
    config.insert("last".into(), last.into());
    save_config(config);
}

pub fn last_opts(config: &Config, kind: Kind, has_audio: bool) -> Option<Opts> {
    saved_to_opts(config.get("last")?.get(kind.name())?, kind, has_audio)
}

fn user_presets(config: &Config) -> Vec<Value> {
    let saved = config.get("presets").and_then(Value::as_array).cloned().unwrap_or_default();
    saved.into_iter().filter(|p| p["name"].is_string() && p["kind"].is_string()).collect()
}

/// Add a preset. One with the same name for the same kind of input is replaced.
fn save_preset(config: &mut Config, name: &str, kind: Kind, o: &Opts) {
    let mut presets = user_presets(config);
    presets.retain(|p| !(same_name(p["name"].as_str().unwrap_or(""), name) && p["kind"] == kind.name()));
    let mut new = Config::new();
    new.insert("name".into(), name.into());
    new.insert("kind".into(), kind.name().into());
    new.extend(opts_to_saved(o));
    presets.push(new.into());
    config.insert("presets".into(), presets.into());
    save_config(config);
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// (name, options) of the presets that suit this input, the user's own first. One of theirs hides a built-in one of the
/// same name.
pub fn presets_for(config: &Config, kind: Kind, has_audio: bool) -> Vec<(String, Opts)> {
    let own = user_presets(config).into_iter().filter(|p| p["kind"] == kind.name())
        .filter_map(|p| Some((p["name"].as_str()?.to_string(), saved_to_opts(&p, kind, has_audio)?)));
    let built_in = BUILTIN_PRESETS.iter().filter(|p| p.1 == kind)
        .filter_map(|(name, _, target, fmt, level)| Some((name.to_string(), plain_opts(*target, fmt, *level)?)));
    let mut out: Vec<(String, Opts)> = Vec::new();
    for (name, o) in own.chain(built_in) {
        if !out.iter().any(|(n, _)| same_name(n, &name)) {
            out.push((name, o));
        }
    }
    out
}

/// 25 MiB, MP4, normal, 2-pass, saturation 130%
pub fn describe(o: &Opts) -> String {
    let mut bits = vec![fmt_size(o.target), o.fmt.name.to_string(), o.level.name().to_string()];
    if o.fmt.kind == Kind::Video {
        if o.encoder != Encoder::Cpu {
            bits.push(o.encoder.label().into());
        } else if o.two_pass {
            bits.push("2-pass".into());
        }
        match o.resolution {
            Resolution::Auto => {}
            Resolution::Original => bits.push("original resolution".into()),
            Resolution::Short(n) => bits.push(format!("{n}p")),
        }
        match o.fps {
            Fps::Original => {}
            Fps::Auto => bits.push("adaptive fps".into()),
            Fps::Rate(r) => bits.push(format!("{} fps", short_number(r.f64(), 3))),
        }
    }
    if o.fmt.kind != Kind::Audio && o.saturation != 100.0 {
        bits.push(format!("saturation {}%", short_number(o.saturation, 2)));
    }
    if o.fmt.kind != Kind::Image && o.sound != Sound::Keep {
        bits.push(if o.sound == Sound::Mute { "muted" } else { "even volume" }.into());
    }
    bits.join(", ")
}

// ── trimming ──

/// None if that is no usable part of the file.
pub fn make_trim(start: f64, end: f64, duration: f64) -> Option<Trim> {
    let length = end.min(duration) - start;
    (start >= 0.0 && length >= 0.1).then_some(Trim { start, length })
}

pub fn trim_text(t: Trim) -> String {
    format!("{} to {}  ({} long)", fmt_time(t.start), fmt_time(t.start + t.length), fmt_time(t.length))
}

/// Start and end of the part to keep: on the trim screen for a file on this computer (`clip`), typed otherwise. Going back
/// returns what was set before.
pub fn ask_trim(duration: f64, current: Option<Trim>, clip: Option<(&Path, &Info)>, target: u64) -> Result<Option<Trim>> {
    let everything = Trim { start: 0.0, length: duration };
    if let Some((path, info)) = clip.filter(|_| screen_works()) {
        let Some((start, end)) = trim_screen(path, info, duration, current, target)? else { return Ok(current) };
        return Ok(match make_trim(start, end, duration) {
            Some(t) if t == everything => None,
            Some(t) => {
                kv("Trim", &trim_text(t));
                Some(t)
            }
            None => {
                console::print("[yellow]That part is too short, keep at least 0.1 seconds[/yellow]");
                current
            }
        });
    }
    let total = fmt_time(duration);
    let check = |t: &str| {
        if t.trim().is_empty() || parse_time(t).is_some() { Ok(()) } else { Err("Type a time like 1:23 or 83.5".to_string()) }
    };
    loop {
        let Some(a) = text_back(&format!("Start at, like 0:15  (length {total})"), "0:00", Some(&check))? else { return Ok(current) };
        let Some(b) = text_back("End at  (Enter = the end)", &total, Some(&check))? else { continue };
        let end = if b == total { Some(duration) } else { parse_time(&b) };
        match parse_time(&a).zip(end).and_then(|(a, b)| make_trim(a, b, duration)) {
            None => console::print("[yellow]The end has to come after the start, and the start before the end of the file[/yellow]"),
            Some(t) if t == everything => return Ok(None),
            Some(t) => {
                kv("Trim", &trim_text(t));
                return Ok(Some(t));
            }
        }
    }
}

// ── the questions ──

/// What the settings menu needs to know about the input.
pub struct Asked<'a> {
    pub kind: Kind,
    pub has_audio: bool,
    pub can_back: bool,
    /// set for a single video or audio file, which can be trimmed
    pub duration: Option<f64>,
    /// the file, for the trim screen
    pub clip: Option<(&'a Path, &'a Info)>,
}

/// The one menu most jobs need: last settings, a preset, or answer everything. `trim` is what was picked before.
/// None means back.
pub fn ask_settings(q: &Asked, config: &mut Config, mut trim: Option<Trim>) -> Result<Option<(Opts, Option<Trim>)>> {
    #[derive(Clone, PartialEq)]
    enum Pick { Use(Box<Opts>), Custom, Trim, Delete }
    loop {
        let last = last_opts(config, q.kind, q.has_audio);
        let mut choices = Vec::new();
        if let Some(o) = &last {
            choices.push(choice(format!("Same as last time  •  {}", describe(o)), Pick::Use(Box::new(o.clone()))));
        }
        let presets = presets_for(config, q.kind, q.has_audio);
        let width = presets.iter().map(|(n, _)| n.chars().count()).max().unwrap_or(0);
        choices.extend(presets.into_iter().map(|(n, o)| choice(format!("{n:<width$}  •  {}", describe(&o)), Pick::Use(Box::new(o)))));
        choices.push(choice("Choose the settings myself", Pick::Custom));
        if q.duration.is_some() {
            let title = trim.map_or("Trim it first (keep only a part)".into(), |t| format!("Trim: {}  •  change", trim_text(t)));
            choices.push(choice(title, Pick::Trim));
        }
        if !user_presets(config).is_empty() {
            choices.push(choice("Delete a saved preset", Pick::Delete));
        }
        let o = match select_back("Settings", choices, q.can_back, None)? {
            None => return Ok(None),
            Some(Pick::Trim) => {
                trim = ask_trim(q.duration.unwrap_or(0.0), trim, q.clip, last.map_or(25 * MIB, |o| o.target))?;
                continue;
            }
            Some(Pick::Delete) => {
                let mut mine = user_presets(config);
                let titles = mine.iter().enumerate().map(|(i, p)| {
                    choice(format!("{}  ({})", p["name"].as_str().unwrap_or(""), p["kind"].as_str().unwrap_or("")), i)
                }).collect();
                if let Some(i) = select_back("Delete which preset?", titles, true, None)? {
                    mine.remove(i);
                    config.insert("presets".into(), mine.into());
                    save_config(config);
                }
                continue;
            }
            Some(Pick::Custom) => match ask_options(q.kind, q.has_audio, config)? {
                None => continue,
                Some(o) => o,
            },
            Some(Pick::Use(o)) => check_encoder(*o),
        };
        remember(config, q.kind, &o);
        return Ok(Some((o, trim)));
    }
}

fn choices_of<T: Copy>(list: &[(&str, T)]) -> Vec<Choice<T>> {
    list.iter().map(|(title, value)| choice(*title, *value)).collect()
}

/// All settings one by one, starting from the ones used last time. Any question can go back to the previous one. Going
/// back out of the very first one returns None.
fn ask_options(kind: Kind, has_audio: bool, config: &Config) -> Result<Option<Opts>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Stage { Size, Format, Level, Encoder, TwoPass, Resolution, Fps, Saturation, Sound }
    use Stage::*;
    const STAGES: [Stage; 9] = [Size, Format, Level, Encoder, TwoPass, Resolution, Fps, Saturation, Sound];
    /// a size from the list, or typing one
    const CUSTOM: u64 = 0;
    let formats = allowed_formats(kind, has_audio);
    let Some(mut o) = last_opts(config, kind, has_audio).or_else(|| plain_opts(25 * MIB, formats.first()?.name, crate::types::Level::Fastest)) else {
        return Ok(None);
    };
    // the menus start at the top the first time
    let mut size = last_opts(config, kind, has_audio).map(|o| o.target);
    let (mut i, mut forward) = (0usize, true);
    loop {
        let Some(stage) = STAGES.get(i) else { return Ok(Some(o)) };
        let video = o.fmt.kind == Kind::Video;
        // Some(true): answered, Some(false): go back, None: the question makes no sense here, skip it either way
        let answered = match stage {
            Size => {
                let mut choices = choices_of(if kind == Kind::Image { &IMAGE_SIZES } else { &OTHER_SIZES });
                choices.push(choice("Custom...  (500 KB, 1.5 MiB, ...)", CUSTOM));
                match select_back("Target size", choices, true, size.as_ref())? {
                    None => Some(false),
                    Some(CUSTOM) => {
                        let check = |t: &str| parse_size(t).map(|_| ()).ok_or("Type a size like 500 KB, 1.5 or 25 MB".to_string());
                        let typed = text_back("Custom size, like 500 KB or 1.5 (MiB when there is no unit)", "", Some(&check))?;
                        let Some(n) = typed.and_then(|t| parse_size(&t)) else { continue };     // the size menu again
                        (o.target, size) = (n, Some(n));
                        Some(true)
                    }
                    Some(n) => {
                        (o.target, size) = (n, Some(n));
                        Some(true)
                    }
                }
            }
            Format => {
                let choices = formats.iter().map(|f| choice(format!("{}  •  {}", f.name, f.group), *f)).collect();
                select_back("Output format", choices, true, Some(&o.fmt))?.map(|f| o.fmt = f).is_some().into()
            }
            Level => {
                let choices = crate::types::Level::ALL.iter().map(|l| choice(l.name(), *l)).collect();
                select_back("Compression level (speed ↔ quality)", choices, true, Some(&o.level))?.map(|l| o.level = l).is_some().into()
            }
            Encoder => {
                let gpus = match o.fmt.gpu {
                    Some(codec) if video => console::status("Checking for GPU encoders...", || gpu_encoders(Some(codec))),
                    _ => Vec::new(),
                };
                if gpus.is_empty() {
                    o.encoder = crate::types::Encoder::Cpu;
                    None
                } else {
                    let mut choices = vec![choice("CPU  -  best quality for the size", crate::types::Encoder::Cpu)];
                    choices.extend(gpus.iter().map(|g| choice(format!("GPU: {}  -  much faster, single pass", g.label()), *g)));
                    select_back("Encode with", choices, true, Some(&o.encoder))?.map(|e| o.encoder = e).is_some().into()
                }
            }
            TwoPass if video && o.encoder == crate::types::Encoder::Cpu => {
                select_back("2-pass encoding? (slower, more accurate size)", choices_of(&[("Yes", true), ("No", false)]), true,
                            Some(&o.two_pass))?.map(|x| o.two_pass = x).is_some().into()
            }
            TwoPass => None,
            Resolution if video => select_back("Resolution (never made larger than the source)", choices_of(&RESOLUTION_CHOICES), true,
                                               Some(&o.resolution))?.map(|r| o.resolution = r).is_some().into(),
            Resolution => {
                o.resolution = crate::types::Resolution::Auto;
                None
            }
            Fps if video => select_back("Frame rate", choices_of(&FPS_CHOICES), true, Some(&o.fps))?.map(|f| o.fps = f).is_some().into(),
            Fps => {
                o.fps = crate::types::Fps::Original;
                None
            }
            Saturation if o.fmt.kind == Kind::Audio => {
                o.saturation = 100.0;
                None
            }
            Saturation => text_back("Saturation multiplier (%)", &short_number(o.saturation, 2), None)?.map(|raw| {
                let val = raw.trim().trim_end_matches('%').trim().parse::<f64>().ok().filter(|x| !x.is_nan());
                if val.is_none() {
                    console::print("[yellow]Invalid value → using 100%[/yellow]");
                }
                o.saturation = val.unwrap_or(100.0).clamp(0.0, 200.0);
            }).is_some().into(),
            Sound if o.fmt.kind == Kind::Image || !has_audio => {
                o.sound = crate::types::Sound::Keep;
                None
            }
            Sound => {
                if o.sound == crate::types::Sound::Mute && !video {
                    o.sound = crate::types::Sound::Keep;
                }
                let mut choices = choices_of(&SOUND_CHOICES);
                choices.retain(|c| video || c.value != crate::types::Sound::Mute);
                select_back("Sound", choices, true, Some(&o.sound))?.map(|s| o.sound = s).is_some().into()
            }
        };
        forward = answered.unwrap_or(forward);
        if forward {
            i += 1;
        } else if i == 0 {
            return Ok(None);
        } else {
            i -= 1;
        }
    }
}

pub fn ask_save_preset(config: &mut Config, kind: Kind, o: &Opts) -> Result<()> {
    let check = |t: &str| {
        if (1..=40).contains(&t.trim().chars().count()) { Ok(()) } else { Err("Type a name (up to 40 characters)".to_string()) }
    };
    if let Some(name) = text_back("Name for this preset", "", Some(&check))? {
        save_preset(config, name.trim(), kind, o);
        kv("Preset", &format!("{}  [green]saved[/]  [dim]({})[/]", escape(name.trim()), escape(&describe(o))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_rates_and_resolutions() {
        for (text, n, d) in [("29.97", 30000, 1001), ("30000/1001", 30000, 1001), ("23.976", 24000, 1001), ("60", 60, 1), ("12.5", 25, 2)] {
            assert_eq!(parse_fps(text), Some(Fps::Rate(Rate::new(n, d).unwrap())), "{text}");
        }
        for text in ["", "abc", "0", "-5", "500", "1/0", "nan", "inf"] {
            assert_eq!(parse_fps(text), None, "{text}");
        }
        assert_eq!((parse_resolution("720p"), parse_resolution("4K")), (Some(Resolution::Short(720)), Some(Resolution::Short(2160))));
        for text in ["", "p", "100", "9999", "+720", "72O"] {
            assert_eq!(parse_resolution(text), None, "{text}");
        }
    }

    #[test]
    fn settings_survive_config_json() {
        let mut o = plain_opts(500_000, "HEVC MP4", Level::Maximum).unwrap();
        o.fps = parse_fps("29.97").unwrap();
        o.resolution = Resolution::Short(720);
        o.sound = Sound::Mute;
        o.saturation = 130.0;
        let saved: Value = opts_to_saved(&o).into();
        assert_eq!(saved["fps"], "30000/1001");
        assert_eq!(saved_to_opts(&saved, Kind::Video, true), Some(o.clone()));
        assert_eq!(saved_to_opts(&saved, Kind::Image, true), None);
        assert_eq!(describe(&o), "500 KB, HEVC MP4, maximum, 2-pass, 720p, 29.97 fps, saturation 130%, muted");
    }

    #[test]
    fn settings_from_older_versions_and_bad_edits() {
        let old = json!({"target": 1000000, "format": "MP4", "level": "fast"});
        assert_eq!(saved_to_opts(&old, Kind::Video, true), plain_opts(1_000_000, "MP4", Level::Fast));
        for (key, bad) in [("target", json!(5)), ("target", json!("5")), ("format", json!("X")), ("level", json!(1)), ("fps", json!("x")),
                           ("saturation", json!(900)), ("resolution", json!("x")), ("sound", json!("loud"))] {
            let mut s = old.clone();
            s[key] = bad;
            assert_eq!(saved_to_opts(&s, Kind::Video, true), None, "{key}");
        }
    }

    #[test]
    fn own_presets_come_first_and_hide_built_in_ones() {
        let mut config = Config::new();
        config.insert("presets".into(), json!([{"name": "balanced", "kind": "video", "target": 5000000, "format": "MP4", "level": "fast"}, 7]));
        let names: Vec<String> = presets_for(&config, Kind::Video, true).into_iter().map(|p| p.0).collect();
        assert_eq!(names, ["balanced", "Quick share", "High quality", "Space saver"]);
    }

    #[test]
    fn parts() {
        assert_eq!(make_trim(1.0, 99.0, 10.0), Some(Trim { start: 1.0, length: 9.0 }));
        assert_eq!(make_trim(5.0, 5.05, 10.0), None);
        assert_eq!(make_trim(11.0, 20.0, 10.0), None);
        assert_eq!(trim_text(Trim { start: 10.0, length: 30.5 }), "0:10 to 0:40.5  (0:30.5 long)");
    }
}
