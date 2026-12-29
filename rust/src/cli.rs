//! Starting ratecap: with nothing (menus), with files dragged onto it (menus for those files), or as a command.

use std::io::IsTerminal;

use clap::{CommandFactory, Parser};

use crate::app::{self, Action};
use crate::common::{fmt_duration, load_config, parse_size, parse_time, to_path, Config, MIB};
use crate::compress::{allowed_formats, format_named, FORMATS};
use crate::console::{self, escape};
use crate::convert::{AudioMode, Container, ConvertOpts};
use crate::desktop;
use crate::ffmpeg::kill_active;
use crate::media::audio_stream;
use crate::options::{check_encoder, last_opts, make_trim, parse_fps, parse_resolution, plain_opts, presets_for};
use crate::types::{Encoder, Error, Fps, Kind, Level, Opts, Resolution, Result, Sound};
use crate::youtube::parse_link;

const RUN: &str = "Run without any questions";
const DETAILS: &str = "Details, together with one of those";

/// Fit video, photos and audio into a file size. Without options you get the menus.
#[derive(Parser)]
#[command(name = "ratecap", version, after_help = "Example: ratecap clip.mp4 --size 25 --start 0:10 --end 0:40")]
struct Args {
    /// Files, folders or a YouTube link
    #[arg(value_name = "FILE")]
    inputs: Vec<String>,
    /// Windows: add ratecap to the right-click "Send to" menu
    #[arg(long)]
    add_to_send_to: bool,

    /// Target size: 25 (MiB), 1.5, 500KB
    #[arg(long, help_heading = RUN, value_parser = |t: &str| parse_size(t).ok_or("not a size like 25, 1.5 or 500KB"))]
    size: Option<u64>,
    /// Use a preset by its name
    #[arg(long, help_heading = RUN)]
    preset: Option<String>,
    /// Use the settings from last time
    #[arg(long, help_heading = RUN)]
    last: bool,
    /// Change the container without re-encoding (video)
    #[arg(long, help_heading = RUN, value_parser = ["mp4", "mkv"])]
    convert: Option<String>,

    /// Output format: mp4, hevc, webm, av1, mp3, m4a, ogg, png, jpg, webp or avif
    #[arg(long, help_heading = DETAILS, value_parser = parse_format)]
    format: Option<&'static str>,
    /// Speed against quality: fastest, fast, normal or maximum
    #[arg(long, help_heading = DETAILS, value_parser = |t: &str| Level::parse(t).ok_or("fastest, fast, normal or maximum"))]
    level: Option<Level>,
    /// CPU or a GPU: cpu, nvenc = NVIDIA, amf = AMD, qsv = Intel
    #[arg(long, help_heading = DETAILS, value_parser = |t: &str| Encoder::parse(t).ok_or("cpu, nvenc, amf or qsv"))]
    encoder: Option<Encoder>,
    /// Skip the first of the two passes
    #[arg(long, help_heading = DETAILS)]
    single_pass: bool,
    /// Auto, original or a height like 1080p or 720p (video)
    #[arg(long, help_heading = DETAILS, value_parser = |t: &str| parse_resolution(t).ok_or("not a resolution like 720p"))]
    resolution: Option<Resolution>,
    /// Original, auto or a rate
    #[arg(long, help_heading = DETAILS, value_parser = |t: &str| parse_fps(t).ok_or("not a frame rate like 30 or 29.97"))]
    fps: Option<Fps>,
    /// 0 to 200, 100 = unchanged
    #[arg(long, help_heading = DETAILS, value_parser = parse_percent)]
    saturation: Option<f64>,
    /// Keep it, even out the volume, or mute (video): keep, even or mute
    #[arg(long, help_heading = DETAILS, value_parser = |t: &str| Sound::parse(t).ok_or("keep, even or mute"))]
    sound: Option<Sound>,
    /// Keep only from here (one file)
    #[arg(long, help_heading = DETAILS, value_parser = |t: &str| parse_time(t).ok_or("not a time like 1:23"))]
    start: Option<f64>,
    /// ...to here
    #[arg(long, help_heading = DETAILS, value_parser = |t: &str| parse_time(t).ok_or("not a time like 1:23"))]
    end: Option<f64>,
    /// With --convert: don't compare the result with the original
    #[arg(long, help_heading = DETAILS)]
    no_verify: bool,
    /// Which files to take from a mixed folder: video, image or audio
    #[arg(long, help_heading = DETAILS, value_parser = |t: &str| Kind::ALL.into_iter().find(|k| k.name() == t).ok_or("video, image or audio"))]
    kind: Option<Kind>,
    /// Files at once
    #[arg(long, help_heading = DETAILS, default_value_t = 1, value_parser = |t: &str| t.parse::<usize>().ok().filter(|n| *n > 0).ok_or("a whole number above 0"))]
    jobs: usize,
    /// Output folder, for this run only
    #[arg(long, help_heading = DETAILS)]
    output: Option<String>,
}

fn parse_format(text: &str) -> std::result::Result<&'static str, String> {
    match text.to_lowercase().as_str() {
        "hevc" => return Ok("HEVC MP4"),
        "av1" => return Ok("AV1 MKV"),
        "jpg" | "jpeg" => return Ok("PNG/JPEG"),
        _ => {}
    }
    let typed = |name: &str| name.to_lowercase().split('/').next().unwrap_or("").replace(' ', "-");
    FORMATS.iter().find(|f| typed(f.name) == text.to_lowercase()).map(|f| f.name)
        .ok_or_else(|| "mp4, hevc, webm, av1, mp3, m4a, ogg, png, jpg, webp or avif".into())
}

fn parse_percent(text: &str) -> std::result::Result<f64, String> {
    text.trim_end_matches('%').parse().ok().filter(|n| (0.0..=200.0).contains(n)).ok_or_else(|| "a percentage from 0 to 200".into())
}

/// Compress options from the command line. Err says what's wrong with them.
fn build_opts(a: &Args, kind: Kind, has_audio: bool, config: &Config) -> std::result::Result<Opts, String> {
    let mut o = if let Some(name) = &a.preset {
        let presets = presets_for(config, kind, has_audio);
        let names = presets.iter().map(|p| p.0.as_str()).collect::<Vec<_>>().join(", ");
        presets.iter().find(|(n, _)| n.to_lowercase() == name.to_lowercase()).map(|p| p.1.clone())
            .ok_or(format!("there is no preset called '{name}' for {} (there is: {names})", kind.noun()))?
    } else if a.last {
        last_opts(config, kind, has_audio).ok_or(format!("there are no settings from last time for {} yet", kind.noun()))?
    } else {
        let default = match kind { Kind::Video => "MP4", Kind::Audio => "M4A", Kind::Image => "PNG/JPEG" };
        plain_opts(25 * MIB, default, Level::Normal).ok_or("no such format")?
    };
    if let Some(fmt) = a.format.and_then(format_named) {
        o.fmt = fmt;
        if !allowed_formats(kind, has_audio).contains(&fmt) {
            return Err(format!("{} can't be saved as {}", kind.noun(), fmt.name));
        }
        if fmt.gpu.is_none() {
            o.encoder = Encoder::Cpu;
        }
    }
    let out = o.fmt.kind;
    if a.resolution.is_some() && out != Kind::Video {
        return Err("--resolution is for videos".into());
    }
    if let Some(sound) = a.sound.filter(|s| *s == Sound::Mute && out != Kind::Video || out == Kind::Image) {
        return Err(format!("--sound {} doesn't work with {}", sound.name(), o.fmt.name));
    }
    if o.sound == Sound::Mute && out != Kind::Video {          // from a preset, with another --format
        o.sound = Sound::Keep;
    }
    o.target = a.size.unwrap_or(o.target);
    o.level = a.level.unwrap_or(o.level);
    o.resolution = a.resolution.unwrap_or(o.resolution);
    o.fps = a.fps.unwrap_or(o.fps);
    o.saturation = a.saturation.unwrap_or(o.saturation);
    o.sound = a.sound.unwrap_or(o.sound);
    if let Some(encoder) = a.encoder {
        if encoder != Encoder::Cpu && o.fmt.gpu.is_none() {
            return Err(format!("no GPU encoder is supported for {}", o.fmt.name));
        }
        o.encoder = encoder;
    }
    o.two_pass &= !a.single_pass;
    Ok(check_encoder(o))
}

/// Everything is on the command line: no questions. 0 = all good, 1 = some files failed, 2 = can't start.
fn run_command(a: &Args) -> Result<i32> {
    let stop = |message: &str| {
        console::print(&format!("[red]{}[/red]", escape(message)));
        Ok(2)
    };
    if a.inputs.iter().any(|x| parse_link(x).is_some()) {
        return stop("YouTube links need the menus: start ratecap with only the link");
    }
    if !app::check_ffmpeg() {
        return Ok(1);
    }
    let config = load_config();
    let out_folder = a.output.as_deref().map(to_path).unwrap_or_else(|| app::output_folder(&config));
    let Some(src) = app::read_source(&a.inputs, &out_folder, a.kind, true)? else { return Ok(2) };
    let mut job = if let Some(container) = &a.convert {
        if src.kind != Kind::Video {
            return stop("only videos can be converted without re-encoding");
        }
        let container = if container == "mp4" { Container::Mp4 } else { Container::Mkv };
        app::make_job(Action::Convert(ConvertOpts { container, audio: AudioMode::Keep, verify: !a.no_verify }), src, &out_folder)
    } else {
        let has_audio = src.several || src.info().is_some_and(|i| audio_stream(i).is_some());
        let opts = match build_opts(a, src.kind, has_audio, &config) {
            Ok(o) => o,
            Err(message) => return stop(&message),
        };
        let mut trim = None;
        if a.start.is_some() || a.end.is_some() {
            let Some(duration) = app::single_duration(&src) else {
                return stop("--start and --end work on one video or audio file at a time");
            };
            trim = make_trim(a.start.unwrap_or(0.0), a.end.unwrap_or(duration), duration);
            if trim.is_none() {
                return stop(&format!("--end has to come after --start, inside the file (it is {} long)", fmt_duration(duration)));
            }
        }
        let mut job = app::make_job(Action::Compress(opts), src, &out_folder);
        job.trim = trim;
        job
    };
    job.workers = a.jobs.min(16);
    Ok(if app::process(&job)?.failures.is_empty() { 0 } else { 1 })
}

fn run(a: &Args) -> Result<i32> {
    if a.add_to_send_to {
        return Ok(match desktop::add_to_send_to() {
            Some(link) => {
                console::print(&format!("[green]Added.[/] Right-click a file, then Send to > ratecap.\n[dim]To remove it, delete {}[/]",
                                        escape(&link.to_string_lossy())));
                0
            }
            None => {
                console::print("[red]Couldn't add it (this only works on Windows)[/red]");
                2
            }
        });
    }
    if a.has_job() {
        return run_command(a);
    }
    app::interactive(&a.inputs)
}

impl Args {
    fn has_job(&self) -> bool {
        self.size.is_some() || self.preset.is_some() || self.last || self.convert.is_some()
    }

    /// Combinations that make no sense.
    fn problem(&self) -> Option<String> {
        if self.has_job() {
            return self.inputs.is_empty().then(|| "say which file to process".into());
        }
        let details = [
            ("--format", self.format.is_some()), ("--level", self.level.is_some()), ("--encoder", self.encoder.is_some()),
            ("--single-pass", self.single_pass), ("--resolution", self.resolution.is_some()), ("--fps", self.fps.is_some()),
            ("--saturation", self.saturation.is_some()), ("--sound", self.sound.is_some()), ("--start", self.start.is_some()),
            ("--end", self.end.is_some()), ("--no-verify", self.no_verify), ("--kind", self.kind.is_some()), ("--jobs", self.jobs != 1),
            ("--output", self.output.is_some())];
        let extra = details.iter().find(|d| d.1 && !self.add_to_send_to)?.0;
        Some(format!("{extra} needs --size, --preset, --last or --convert as well"))
    }
}

pub fn main() -> i32 {
    let a = Args::parse();
    if let Some(problem) = a.problem() {
        Args::command().error(clap::error::ErrorKind::MissingRequiredArgument, problem).exit();
    }
    // Ctrl+C stops the running programs, then everything unwinds and cleans up. A second one doesn't wait for that.
    let _ = ctrlc::set_handler(|| {
        if crate::ffmpeg::cancelled() {
            console::print_raw("\x1b[?25h");       // the bars hide the cursor
            std::process::exit(130);
        }
        kill_active();
        // A closed terminal window ends up here too, and the open question would then wait for an answer forever.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
            std::process::exit(130);
        });
    });
    match run(&a) {
        Ok(code) => code,
        Err(Error::Interrupted) => {
            console::print("\n[yellow]Cancelled[/yellow]");
            130
        }
        Err(e) => {
            console::print(&format!("\n[bold red]Unexpected error:[/] {}", escape(&e.to_string())));
            // files were dropped on the icon: the window would vanish
            if cfg!(windows) && !a.has_job() && !a.inputs.is_empty() && std::io::stdin().is_terminal() {
                console::print("Press Enter to close");
                let _ = std::io::stdin().read_line(&mut String::new());
            }
            1
        }
    }
}
