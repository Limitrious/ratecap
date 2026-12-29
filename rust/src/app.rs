//! One job from start to finish: read the input, ask what to do, process the files, offer what's next.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use serde_json::Value;

use crate::avchd::{ask_burn, ask_burn_quality, burn_quality, find_avchd_stream, inspect_clip, is_mts, plan_burn, BurnQuality, Clip};
use crate::common::*;
use crate::compress::{already_fits, compress_one, save_part, Fits};
use crate::console::{self, escape, kv, section};
use crate::convert::{ask_convert_options, convert_one, AudioMode, Container, ConvertOpts};
use crate::desktop;
use crate::ffmpeg::ffmpeg_is_here;
use crate::media::*;
use crate::options::{ask_save_preset, ask_settings, ask_trim, describe, last_opts, trim_text, Asked};
use crate::progress::{Lane, Ui};
use crate::prompts::{choice, choose_items, confirm, path as ask_path, select, select_back, text as ask_text};
use crate::types::{fail, Burn, Error, Kind, Opts, Result, Trim};
use crate::youtube::{ask_quality, download_one, parse_link, youtube_flow, Link, Plan};

/// What was dragged in: local files of one kind, or a YouTube plan.
pub struct Source {
    pub kind: Kind,
    local: Vec<PathBuf>,
    /// ffprobe's answer for the files that were looked at already
    infos: HashMap<PathBuf, Info>,
    /// recording dates of Handycam clips
    clips: HashMap<PathBuf, Clip>,
    root: Option<PathBuf>,
    /// results go into a subfolder with this name
    folder: Option<String>,
    youtube: Option<(Link, Plan)>,
    /// a folder or several files, even if only one was picked
    pub several: bool,
}

impl Source {
    fn new(kind: Kind, local: Vec<PathBuf>) -> Source {
        Source { kind, local, infos: HashMap::new(), clips: HashMap::new(), root: None, folder: None, youtube: None, several: false }
    }

    fn from_plan(link: Link, plan: Plan) -> Source {
        let mut src = Source::new(Kind::Video, Vec::new());
        src.set_plan(link, plan);
        src
    }

    fn set_plan(&mut self, link: Link, plan: Plan) {
        self.kind = if plan.quality.audio_only { Kind::Audio } else { Kind::Video };
        self.folder = plan.folder.clone();
        self.several = plan.entries.len() > 1;
        self.youtube = Some((link, plan));
    }

    /// Everything ffprobe says, when it is a single file.
    pub fn info(&self) -> Option<&Info> {
        if self.several { None } else { self.infos.get(self.local.first()?) }
    }

    fn is_mts(&self) -> bool {
        !self.local.is_empty() && self.local.iter().all(|f| is_mts(f))
    }

    fn plan(&self) -> Option<&Plan> {
        self.youtube.as_ref().map(|y| &y.1)
    }
}

pub enum Action {
    Compress(Opts),
    /// save the trimmed part, no size limit
    Trim,
    Convert(ConvertOpts),
    /// burn in the recording date in high quality
    Burn(BurnQuality),
    /// a YouTube video as it is
    Download,
}

#[derive(Clone)]
pub struct Item {
    n: usize,
    title: String,
    from: From,
}

#[derive(Clone)]
enum From {
    File(PathBuf),
    Url(String),
}

/// Everything needed to process the files without asking anything more (so failed ones can be retried).
pub struct Job {
    action: Action,
    source: Source,
    items: Vec<Item>,
    dest: PathBuf,
    pub trim: Option<Trim>,
    burns: HashMap<PathBuf, Burn>,
    pub workers: usize,
    /// compress files that already fit too
    force: bool,
}

impl Job {
    fn opts(&self) -> Option<&Opts> {
        if let Action::Compress(o) = &self.action { Some(o) } else { None }
    }
}

/// False (after saying so) if ffmpeg is missing.
pub fn check_ffmpeg() -> bool {
    let here = ffmpeg_is_here();
    if !here {
        console::print("[bold red]FFmpeg / ffprobe not found in PATH[/bold red]");
        console::print("Download full build → https://www.gyan.dev/ffmpeg/builds/");
    }
    here
}

// ── input ──

/// Dragging several files into the window pastes them as one line: "a.mp4" "b.mp4" ... Split that into paths.
fn split_paths(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    let one = raw.trim_matches(['"', '\'']).to_string();
    if raw.is_empty() || to_path(&one).exists() || parse_link(&one).is_some() {
        return vec![one];
    }
    let (mut parts, mut rest) = (Vec::new(), raw);
    while !rest.is_empty() {
        let quoted = rest.strip_prefix('"').and_then(|r| r.split_once('"')).filter(|(inside, _)| !inside.is_empty());
        let (part, after) = quoted.unwrap_or_else(|| rest.split_once(char::is_whitespace).unwrap_or((rest, "")));
        parts.push(part.to_string());
        rest = after.trim_start();
    }
    if parts.len() > 1 && parts.iter().any(|p| to_path(p).exists()) { parts } else { vec![one] }
}

fn folder_name(p: &Path) -> String {
    let name: String = p.file_name().unwrap_or_default().to_string_lossy().chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    if name.is_empty() { "files".into() } else { name }
}

type Found = Vec<(Kind, Vec<PathBuf>)>;

/// The files to work on when a folder holds several kinds. None if the wanted kind isn't there.
fn pick_kind(mut found: Found, kind: Option<Kind>, quiet: bool) -> Result<Option<(Kind, Vec<PathBuf>)>> {
    let chosen = if let Some(k) = kind {
        k
    } else if found.len() == 1 {
        found[0].0
    } else if quiet {
        let most = found.iter().map(|(_, f)| f.len()).max();
        found.iter().find(|(_, f)| Some(f.len()) == most).map_or(Kind::Video, |x| x.0)
    } else {
        let choices = found.iter().map(|(k, files)| choice(format!("{} {}", files.len(), k.noun()), *k)).collect();
        select("There are different kinds of files. Which ones do you want to process?", choices, None)?
    };
    let i = found.iter().position(|(k, _)| *k == chosen);
    Ok(i.map(|i| found.swap_remove(i)))
}

fn short_list(names: &[String], most: usize) -> String {
    escape(&names[..names.len().min(most)].join(", ")) + if names.len() > most { "..." } else { "" }
}

fn total_size(files: &[PathBuf]) -> String {
    fmt_bytes(files.iter().map(|f| file_size(f)).sum())
}

/// Turn dragged-in paths into a Source. Prints what's wrong and returns None if there is nothing usable. With `quiet`
/// nothing is asked.
pub fn read_source(parts: &[String], out_folder: &Path, kind: Option<Kind>, quiet: bool) -> Result<Option<Source>> {
    let paths: Vec<PathBuf> = parts.iter().map(|p| to_path(p)).collect();
    let gone: Vec<String> = paths.iter().filter(|p| !p.exists()).map(|p| name_of(p)).collect();
    let nothing = |message: &str| {
        console::print(&format!("[red]{message}[/red]"));
        Ok(None)
    };
    if !gone.is_empty() {
        console::print(&format!("[red]Not found:[/red] {}", short_list(&gone, 5)));
        return Ok(None);
    }
    match paths.as_slice() {
        [path] if path.is_file() => {
            let info = match get_media_info(path) {
                Ok(info) => info,
                Err(Error::Interrupted) => return Err(Error::Interrupted),
                Err(_) => return nothing("ffprobe can't read that file, is it really media?"),
            };
            let Some(found) = detect_type(&info) else { return nothing("No audio/video/image stream found in that file") };
            kv("Source", &escape(&name_of(path)));
            for (label, text) in media_lines(&info, path, found) {
                kv(label, &escape(&text));
            }
            let mut src = Source::new(found, paths.clone());
            src.infos.insert(path.clone(), info);
            Ok(Some(src))
        }
        [path] => read_folder(path, out_folder, kind, quiet),
        _ => read_several(&paths, out_folder, kind, quiet),
    }
}

fn read_folder(path: &Path, out_folder: &Path, kind: Option<Kind>, quiet: bool) -> Result<Option<Source>> {
    let stream = find_avchd_stream(path);           // a camcorder card or a copy of it
    let found = console::status("Scanning folder...", || match &stream {
        Some(dir) => {
            let mut files: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path())
                .filter(|p| is_mts(p)).collect();
            files.sort_by_key(|p| name_of(p).to_lowercase());
            vec![(Kind::Video, files)]
        }
        None => collect_media(path, out_folder),
    });
    if found.is_empty() {
        console::print("[red]No video, photo or audio files found in that folder[/red]");
        return Ok(None);
    }
    let Some((chosen, local)) = pick_kind(found, kind, quiet)? else {
        console::print(&format!("[red]No {} found in that folder[/red]", kind.map_or("files", Kind::noun)));
        return Ok(None);
    };
    let mut folder = folder_name(path);
    if stream.is_some() && ["VIDEOS", "STREAM", "BDMV", "AVCHD", "PRIVATE"].contains(&folder.to_uppercase().as_str()) {
        folder = "handycam".into();
    }
    kv("Source", &escape(&path.to_string_lossy()));
    kv("Found", &format!("{}{} {}, {}", if stream.is_some() { "[bold]AVCHD recording[/], " } else { "" }, local.len(), chosen.noun(),
                         total_size(&local)));
    let mut src = Source::new(chosen, local);
    (src.root, src.folder, src.several) = (Some(path.to_path_buf()), Some(folder), true);
    Ok(Some(src))
}

/// Several files (or folders) dragged in together.
fn read_several(paths: &[PathBuf], out_folder: &Path, kind: Option<Kind>, quiet: bool) -> Result<Option<Source>> {
    let (mut found, mut skipped, mut infos): (Found, Vec<String>, _) = (Vec::new(), Vec::new(), HashMap::new());
    let mut files: Vec<PathBuf> = Vec::new();
    let probed = console::status("Reading files...", || {
        for p in paths {
            let more = if p.is_dir() { collect_media(p, out_folder).into_iter().flat_map(|x| x.1).collect() } else { vec![p.clone()] };
            for f in more {
                if !files.contains(&f) {
                    files.push(f);
                }
            }
        }
        probe_files(&files)
    });
    for (f, info) in files.iter().zip(probed) {
        let Some((info, mut k)) = info.and_then(|i| detect_type(&i).map(|k| (i, k))) else {
            skipped.push(name_of(f));
            continue;
        };
        if k == Kind::Video && file_kind(f) == Some(Kind::Image) {
            k = Kind::Image;                        // some photos claim to have a duration
        }
        match found.iter_mut().find(|x| x.0 == k) {
            Some((_, list)) => list.push(f.clone()),
            None => found.push((k, vec![f.clone()])),
        }
        infos.insert(f.clone(), info);
    }
    if !skipped.is_empty() {
        console::print(&format!("[yellow]Skipped {} file(s) that can't be read as media: {}[/yellow]", skipped.len(), short_list(&skipped, 4)));
    }
    if found.is_empty() {
        console::print("[red]No video, photo or audio files in that selection[/red]");
        return Ok(None);
    }
    let Some((chosen, mut local)) = pick_kind(found, kind, quiet)? else {
        console::print(&format!("[red]No {} in that selection[/red]", kind.map_or("files", Kind::noun)));
        return Ok(None);
    };
    local.sort_by(|a, b| natural_cmp(a, b));
    kv("Source", &format!("{} files dragged in", files.len()));
    kv("Found", &format!("{} {}, {}", local.len(), chosen.noun(), total_size(&local)));
    let mut src = Source::new(chosen, local);
    // all from one folder: like dragging that folder in
    src.root = src.local[0].parent().filter(|p| src.local.iter().all(|f| f.parent() == Some(p))).map(Path::to_path_buf);
    src.folder = src.root.as_deref().map(folder_name);
    (src.infos, src.several) = (infos, true);
    Ok(Some(src))
}

pub fn output_folder(config: &Config) -> PathBuf {
    match config.get("output_folder").and_then(Value::as_str).filter(|x| !x.is_empty()) {
        Some(text) => to_path(text),
        None => base_dir().join("output"),
    }
}

/// Section 1: ask for the input until there is something to work with. `given` is what the program was started with.
fn ask_source(config: &mut Config, given: &[String]) -> Result<Source> {
    section("1  Input");
    let mut out_folder = output_folder(config);
    kv("Output", &format!("{}  [dim](Enter with nothing typed = change it)[/]", escape(&out_folder.to_string_lossy())));
    let mut given = given.to_vec();
    loop {
        let parts = if given.is_empty() {
            split_paths(&ask_path("Video, photo, audio, folder or YouTube link")?)
        } else {
            std::mem::take(&mut given)
        };
        if parts == [""] {
            let new = ask_text("New output folder (Enter = keep current)", "", None)?;
            let new = new.trim().trim_matches(['"', '\'']);
            if !new.is_empty() {
                let p = to_path(new);
                match std::fs::create_dir_all(&p) {
                    Err(e) => console::print(&format!("[red]Cannot use that folder:[/] {}", escape(&e.to_string()))),
                    Ok(()) => {
                        config.insert("output_folder".into(), p.to_string_lossy().into());
                        save_config(config);
                        kv("Output", &format!("{}  [green]saved[/]", escape(&p.to_string_lossy())));
                        out_folder = p;
                    }
                }
            }
            continue;
        }
        if let [Some(link)] = parts.iter().map(|p| parse_link(p)).collect::<Vec<_>>().as_slice() {
            if let Some(plan) = youtube_flow(link)? {
                return Ok(Source::from_plan(link.clone(), plan));
            }
            continue;
        }
        if let Some(src) = read_source(&parts, &out_folder, None, false)? {
            return Ok(src);
        }
    }
}

/// Handycam clips: read their recording dates, for the pick list and the burn-in.
fn read_dates(src: &mut Source) {
    if !src.is_mts() {
        return;
    }
    console::status("Reading recording dates...", || {
        let new: Vec<PathBuf> = src.local.iter().filter(|f| !src.infos.contains_key(*f)).cloned().collect();
        let probed = probe_files(&new);
        src.infos.extend(new.into_iter().zip(probed).filter_map(|(f, i)| Some((f, i?))));       // unreadable files are reported later
        src.clips = src.local.iter().filter_map(|f| Some((f.clone(), inspect_clip(f, src.infos.get(f)?)))).collect();
    });
}

/// Bulk: all of them, or only the ones ticked in a list.
fn pick_files(src: &mut Source) -> Result<()> {
    if src.local.len() < 2 {
        return Ok(());
    }
    let mts = src.is_mts();
    let labels: Vec<String> = src.local.iter().map(|f| {
        let size = fmt_bytes(file_size(f));
        if mts {
            let clip = src.clips.get(f);
            let when = clip.and_then(|c| c.first).map_or("no date".into(), |d| d.format("%d-%m-%Y %H:%M:%S").to_string());
            let length = clip.map(|c| fmt_duration(c.duration)).unwrap_or_default();
            return format!("{:<12} {when:<19} {length:>7}  {size:>10}", name_of(f));
        }
        let name = src.root.as_ref().and_then(|r| f.strip_prefix(r).ok()).map_or_else(|| name_of(f), |p| p.to_string_lossy().into_owned());
        format!("{name}   {size}")
    }).collect();
    let picked = choose_items(&labels, if mts { "clips" } else { src.kind.noun() })?;
    src.local = picked.iter().map(|i| src.local[*i].clone()).collect();
    if src.local.len() < labels.len() {
        kv("Selected", &format!("{} of {}", src.local.len(), labels.len()));
    }
    Ok(())
}

// ── options ──

pub fn make_job(action: Action, source: Source, out_folder: &Path) -> Job {
    let mut dest = out_folder.join(output_category(&action, &source));
    if let Some(folder) = &source.folder {
        dest.push(folder);
    }
    let items = match source.plan() {
        Some(plan) => plan.entries.iter().map(|e| (e.title.clone(), From::Url(e.url.clone()))).collect::<Vec<_>>(),
        None => source.local.iter().map(|f| (name_of(f), From::File(f.clone()))).collect(),
    };
    let items = items.into_iter().enumerate().map(|(i, (title, from))| Item { n: i + 1, title, from }).collect();
    Job { action, source, items, dest, trim: None, burns: HashMap::new(), workers: 1, force: false }
}

/// Which subfolder of the output folder a job's results go into.
fn output_category(action: &Action, src: &Source) -> &'static str {
    let avchd = src.is_mts();
    match action {
        Action::Download => "youtube",
        Action::Compress(_) if src.youtube.is_some() => "youtube_compressed",
        Action::Compress(_) => if avchd { "avchd_compressed" } else { "compressed" },
        Action::Convert(_) => if avchd { "avchd_converted" } else { "converted" },
        Action::Trim => "trimmed",
        Action::Burn(_) => "avchd_datecode",
    }
}

/// Length of the one video or audio file of this job, None when there are several or it is a photo.
pub fn single_duration(src: &Source) -> Option<f64> {
    if src.kind == Kind::Image || src.several {
        return None;
    }
    match src.plan() {
        Some(plan) => plan.duration.filter(|d| *d > 0.0),
        None => get_duration(src.info()?).ok(),
    }
}

fn has_audio(src: &Source) -> bool {
    src.youtube.is_some() || src.several || src.info().is_some_and(|i| audio_stream(i).is_some())
}

#[derive(Clone, Copy, PartialEq)]
enum What { Compress, Trim, Convert }

/// What to do with ordinary files. Trimming is not a job of its own that ends there: right after it comes the choice to
/// compress the part or just save it.
fn ask_action(src: &Source, config: &Config) -> Result<(What, Option<Trim>)> {
    let duration = single_duration(src);
    let mut choices = vec![choice("Compress to a target size", What::Compress)];
    if duration.is_some() {
        choices.push(choice("Trim it first, then compress it or just save that part", What::Trim));
    }
    if src.kind == Kind::Video {
        choices.push(choice("Convert without re-encoding (lossless, e.g. camcorder MTS to MP4)", What::Convert));
    }
    if choices.len() == 1 {
        return Ok((What::Compress, None));
    }
    loop {
        let what = select("What do you want to do?", choices.clone(), None)?;
        let (What::Trim, Some(duration)) = (what, duration) else { return Ok((what, None)) };
        let target = last_opts(config, src.kind, has_audio(src)).map_or(25 * MIB, |o| o.target);
        let clip = src.local.first().zip(src.info()).map(|(p, i)| (p.as_path(), i));
        let Some(trim) = ask_trim(duration, None, clip, target)? else { continue };
        let save = if src.kind == Kind::Video { "Just save it (exact start, very high quality, no size limit)" } else {
            "Just save it (without re-encoding)" };
        let choices = vec![choice("Compress to a target size", What::Compress), choice(save, What::Trim)];
        if let Some(what) = select_back("What do you want to do with this part?", choices, true, None)? {
            return Ok((what, Some(trim)));
        }
    }
}

/// Section 2: what to do and how. None when there is nothing left to do.
fn ask_job(mut src: Source, config: &mut Config) -> Result<Option<Job>> {
    section("2  Options");
    let (mut burns, mut trim, mut action) = (HashMap::new(), None, None);
    let clips: Vec<(PathBuf, Clip)> = src.local.iter().filter_map(|f| Some((f.clone(), src.clips.get(f)?.clone()))).collect();
    if src.is_mts() && ask_burn(&clips.iter().map(|c| &c.1).collect::<Vec<_>>())? {
        let choices = vec![choice("Keep high quality (no size limit)", true), choice("Compress to a target size", false)];
        let high_quality = select("How should it be saved?", choices, None)?;
        let planned = plan_burn(&clips)?;
        let before = src.local.len();
        src.local.retain(|f| !matches!(planned.get(f), Some(None)));
        if src.local.len() < before {
            console::print(&format!("[yellow]Skipping {} clip(s) without a recording date[/yellow]", before - src.local.len()));
        }
        if src.local.is_empty() {
            console::print("[yellow]Nothing left to process[/yellow]");
            return Ok(None);
        }
        burns = planned.into_iter().filter_map(|(f, b)| Some((f, b?))).collect();
        if high_quality {
            action = Some(Action::Burn(ask_burn_quality(config)?));
        }
    } else if src.youtube.is_none() {
        let what;
        (what, trim) = ask_action(&src, config)?;
        action = match what {
            What::Compress => None,
            What::Trim => Some(Action::Trim),
            What::Convert => Some(Action::Convert(ask_convert_options(config)?)),
        };
    }
    let action = match action {
        Some(a) => a,
        None => {
            let Some((action, new_trim)) = ask_compress(&mut src, config, trim)? else { return Ok(None) };
            trim = new_trim;
            action
        }
    };

    let mut job = make_job(action, src, &output_folder(config));
    (job.trim, job.burns) = (trim, burns);
    if let (Some(o), [f]) = (job.opts(), job.source.local.as_slice()) {
        let fits = job.source.infos.get(f).and_then(|info| already_fits(f, info, o, job.burns.get(f), job.trim));
        if fits == Some(Fits::Keep) {
            console::print(&format!("[yellow]This file is already under {}.[/yellow]", fmt_size(o.target)));
            if !confirm("Compress it anyway? (it won't get bigger)", false)? {
                return Ok(None);
            }
            job.force = true;
        }
    }
    job.workers = ask_parallel(&job, config)?;
    Ok(Some(job))
}

/// The compress settings, or for YouTube maybe only the download. None: back to the input.
fn ask_compress(src: &mut Source, config: &mut Config, trim: Option<Trim>) -> Result<Option<(Action, Option<Trim>)>> {
    loop {
        if src.plan().is_some_and(|p| !p.quality.compress) {
            return Ok(Some((Action::Download, None)));
        }
        let q = Asked {
            kind: src.kind, has_audio: has_audio(src), can_back: src.youtube.is_some(), duration: single_duration(src),
            clip: src.local.first().zip(src.info()).map(|(p, i)| (p.as_path(), i)),
        };
        if let Some((opts, trim)) = ask_settings(&q, config, trim)? {
            return Ok(Some((Action::Compress(opts), trim)));
        }
        // back out to this download's own quality/compress questions, not the whole playlist lookup
        let Some((link, mut plan)) = src.youtube.clone() else { return Ok(None) };
        match ask_quality(plan.entries.len(), &plan.heights, Some(plan.quality), true)? {
            Some(quality) => plan.quality = quality,
            // backed past "Download as" too: there's nothing closer, start over
            None => match youtube_flow(&link)? {
                Some(new) => plan = new,
                None => return Ok(None),
            },
        }
        src.set_plan(link, plan);
    }
}

/// How many files to process at once.
fn ask_parallel(job: &Job, config: &mut Config) -> Result<usize> {
    let (n, cpus, youtube) = (job.items.len(), cpu_count(), job.source.youtube.is_some());
    let suggested = if youtube {                    // limited by bandwidth, not CPU; keep it modest either way
        n.min(4)
    } else if matches!(job.action, Action::Convert(_)) {        // a stream copy barely touches the CPU, so this scales further
        n.min(8).min(cpus)
    } else {                                        // a real re-encode per file, don't oversubscribe the CPU
        n.min(4).min((cpus / 2).max(1))
    };
    if suggested < 2 {
        return Ok(1);
    }
    const CUSTOM: usize = 0;
    let saved = config.get("parallel").and_then(Value::as_u64).unwrap_or(1) as usize;
    let mut choices = vec![choice("One at a time", 1), choice(format!("{suggested} at a time  (suggested for this computer)"), suggested)];
    if saved != suggested && (2..=n).contains(&saved) {
        choices.push(choice(format!("{saved} at a time  (last used)"), saved));
    }
    choices.push(choice("Custom...", CUSTOM));
    let noun = if youtube { "downloads" } else { "files" };
    let mut workers = select(&format!("Process how many {noun} at once?"), choices, Some(&saved.max(1)))?;
    if workers == CUSTOM {
        let cap = n.min(16);
        let read = |t: &str| t.trim().parse::<usize>().ok().filter(|x| (1..=cap).contains(x));
        let check = |t: &str| read(t).map(|_| ()).ok_or(format!("Enter 1-{cap}"));
        workers = read(&ask_text(&format!("How many at once? (1-{cap})"), &suggested.min(cap).to_string(), Some(&check))?).unwrap_or(1);
    }
    config.insert("parallel".into(), workers.into());
    save_config(config);
    if workers > 1 {
        kv("Parallel", &format!("{workers} at a time"));
    }
    Ok(workers)
}

// ── processing ──

fn print_job(job: &Job) {
    let kept = |a: AudioMode| if a == AudioMode::Keep { "kept" } else { "to AAC" };
    let plan = job.source.plan();
    if let Some(q) = plan.map(|p| p.quality) {
        let what = if q.audio_only { "audio only".into() } else if q.height > 0 { format!("video up to {}p", q.height) } else {
            "video, best quality".into() };
        kv("Job", &format!("YouTube download, {what}"));
    }
    match &job.action {
        Action::Compress(o) => kv(if plan.is_some() { "Then" } else { "Job" }, &format!(
            "{}compress to {}", if job.burns.is_empty() { "" } else { "Burn in date and " }, describe(o))),
        Action::Trim => kv("Job", "Save the trimmed part"),
        Action::Convert(c) => kv("Job", &format!(
            "Lossless convert to {}, audio {}, verify {}", if c.container == Container::Mp4 { "MP4" } else { "MKV" }, kept(c.audio),
            if c.verify { "on" } else { "off" })),
        Action::Burn(b) => kv("Job", &format!("Burn in recording date, H.264 MP4, CRF {}, {}, audio {}", b.crf, b.preset, kept(b.audio))),
        Action::Download => {}
    }
    if let Some(t) = job.trim {
        kv("Trim", &trim_text(t));
    }
    kv("Files", &job.items.len().to_string());
    kv("Output", &escape(&job.dest.to_string_lossy()));
    console::print("");
}

/// How one file ended.
enum End {
    Done(PathBuf),
    /// left alone because it already fits
    Skipped,
}

#[derive(Default)]
pub struct Outcome {
    pub results: Vec<PathBuf>,
    pub failures: Vec<Item>,
    skipped: usize,
}

fn move_to_free_name(path: &Path, dest: &Path) -> Result<PathBuf> {
    let dst = unique_path(dest, &stem_of(path), &ext_of(path))?;
    std::fs::rename(path, &dst)?;
    Ok(dst)
}

impl Job {
    /// Make the finished file for one that is on this computer.
    fn make(&self, path: &Path, info: &Info, lane: &Lane, threads: Option<usize>) -> Result<End> {
        let done = match &self.action {
            Action::Convert(c) => convert_one(path, &self.dest, c, info, lane)?,
            Action::Trim => match self.trim {
                Some(trim) => save_part(path, &self.dest, info, lane, trim)?,
                None => return fail("Nothing was picked to trim"),
            },
            Action::Burn(q) => match self.burns.get(path) {
                Some(burn) => burn_quality(path, &self.dest, &format!("{}_datecode", stem_of(path)), info, burn, q, lane, threads)?,
                None => return fail(UNREADABLE),
            },
            Action::Compress(o) => {
                let burn = self.burns.get(path);
                if !self.force && already_fits(path, info, o, burn, self.trim) == Some(Fits::Keep) {
                    if self.source.youtube.is_none() {
                        return Ok(End::Skipped);
                    }
                    lane.tag("already fits, not re-encoded");
                    move_to_free_name(path, &self.dest)?
                } else {
                    compress_one(path, &self.dest, o, info, lane, burn, threads, self.trim)?
                }
            }
            Action::Download => path.to_path_buf(),
        };
        Ok(End::Done(done))
    }

    /// One item from start to finish, also gives the size it had before.
    fn run_item(&self, item: &Item, lane: &Lane, temp: Option<&Path>, threads: Option<usize>) -> Result<(End, Option<u64>)> {
        let url = match &item.from {
            From::File(path) => {
                let size = path.metadata()?.len();
                let end = match self.source.infos.get(path) {
                    Some(info) => self.make(path, info, lane, threads),
                    None => self.make(path, &get_media_info(path)?, lane, threads),
                };
                return Ok((end?, Some(size)));
            }
            From::Url(url) => url,
        };
        let Some(plan) = self.source.plan() else { return fail("There is nothing to download") };
        let prefix = if self.source.several { format!("{:02} - ", item.n) } else { String::new() };
        let path = download_one(url, temp.unwrap_or(&self.dest), &prefix, &plan.quality, lane)?;
        match (&self.action, temp) {
            // another video with the same title may already be there
            (Action::Download, Some(_)) => Ok((End::Done(move_to_free_name(&path, &self.dest)?), None)),
            // playlists skip videos that an earlier run already saved
            (Action::Download, None) => Ok((End::Done(path), None)),
            _ => {
                let size = file_size(&path);
                let end = self.make(&path, &get_media_info(&path)?, lane, threads)?;
                let _ = std::fs::remove_file(&path);        // keep only the compressed copy
                Ok((end, Some(size)))
            }
        }
    }
}

/// Process every item of the job, several at once if it says so. One bad file never stops the rest.
pub fn process(job: &Job) -> Result<Outcome> {
    section("3  Processing");
    print_job(job);
    let (src, dest, total) = (&job.source, &job.dest, job.items.len());
    let workers = job.workers.clamp(1, total.max(1));
    let threads = (workers > 1).then(|| ffmpeg_threads(workers));
    let new_folder = !dest.exists();
    std::fs::create_dir_all(dest)?;
    let started = Instant::now();
    let outcome = Mutex::new(Outcome::default());
    {
        let temp = if src.youtube.is_some() && (job.opts().is_some() || !src.several) {
            Some(tempfile::Builder::new().prefix(".tmp_download_").tempdir_in(dest)?)
        } else {
            None
        };
        let ui = Ui::new(total, workers);
        let next = AtomicUsize::new(0);
        let work = |lane: Lane| {
            while let Some((i, item)) = { let i = next.fetch_add(1, Ordering::SeqCst); job.items.get(i).map(|x| (i + 1, x)) } {
                lane.begin(i, &item.title);
                let t = Instant::now();
                let result = job.run_item(item, &lane, temp.as_ref().map(|t| t.path()), threads);
                let secs = t.elapsed().as_secs_f64();
                match result {
                    Err(Error::Interrupted) => return,
                    Ok((End::Done(dst), size)) => {
                        lane.done(i, &item.title, &dst, secs, size);
                        outcome.lock().unwrap().results.push(dst);
                    }
                    Ok((End::Skipped, _)) => {
                        let target = job.opts().map_or(0, |o| o.target);
                        lane.skipped(i, &item.title, &format!("already under {}", fmt_size(target)));
                        outcome.lock().unwrap().skipped += 1;
                    }
                    Err(e) => {
                        lane.fail(i, &item.title, &e.to_string(), secs);
                        outcome.lock().unwrap().failures.push(item.clone());
                    }
                }
            }
        };
        std::thread::scope(|s| {
            for n in 0..workers {
                let (lane, work) = (ui.lane(n), &work);
                s.spawn(move || work(lane));
            }
        });
        ui.finish();
    }
    if new_folder {
        let _ = std::fs::remove_dir(dest);          // nothing came of it: only works on an empty folder
    }
    if crate::ffmpeg::cancelled() {
        return Err(Error::Interrupted);
    }

    let mut out = outcome.into_inner().unwrap_or_default();
    out.failures.sort_by_key(|i| i.n);
    let color = if out.failures.is_empty() { "green" } else { "yellow" };
    let mut line = format!("[{color}]{} of {total} file(s)[/] in {}", out.results.len(), fmt_secs(started.elapsed().as_secs_f64()));
    if out.skipped > 0 {
        line += &format!("   [accent]{} skipped[/]", out.skipped);
    }
    if !out.failures.is_empty() {
        line += &format!("   [red]{} failed[/]", out.failures.len());
    }
    kv("Finished", &line);
    if !out.results.is_empty() {
        kv("Total size", &total_size(&out.results));
        kv("Output", &escape(&dest.to_string_lossy()));
    }
    if out.skipped > 0 {
        kv("Skipped", "already small enough, the originals are where they were");
    }
    Ok(out)
}

// ── what's next ──

/// After a job: open the folder, copy the result, retry, save a preset. True = do another job, false = quit.
fn finish_menu(job: &mut Job, mut out: Outcome, config: &mut Config) -> Result<bool> {
    #[derive(Clone, Copy, PartialEq)]
    enum Next { Again, Retry, Open, Copy, Preset, Quit }
    let mut default = if out.failures.is_empty() { Next::Again } else { Next::Retry };
    loop {
        let done: Vec<PathBuf> = out.results.iter().filter(|r| r.exists()).cloned().collect();
        let mut choices = vec![choice("Process something else", Next::Again)];
        if !out.failures.is_empty() {
            choices.push(choice(format!("Retry the {} failed file(s)", out.failures.len()), Next::Retry));
        }
        if !done.is_empty() {
            choices.push(choice("Open the output folder", Next::Open));
            if desktop::can_copy_files(done.len()) {
                choices.push(choice(if done.len() == 1 { "Copy the file, to paste it into a chat".into() } else {
                    format!("Copy the {} files, to paste them into a chat", done.len()) }, Next::Copy));
            }
        }
        if job.opts().is_some() {
            choices.push(choice("Save these settings as a preset", Next::Preset));
        }
        choices.push(choice("Quit", Next::Quit));
        console::print("");
        let next = select("What's next?", choices, Some(&default))?;
        default = Next::Again;
        match next {
            Next::Again => return Ok(true),
            Next::Quit => return Ok(false),
            Next::Retry => {
                job.items = std::mem::take(&mut out.failures);
                let more = process(job)?;
                out.results.extend(more.results);
                out.failures = more.failures;
            }
            Next::Open => {
                if !desktop::open_folder(if done.len() == 1 { &done[0] } else { &job.dest }) {
                    console::print(&format!("[yellow]Couldn't open it, the folder is {}[/yellow]", escape(&job.dest.to_string_lossy())));
                }
            }
            Next::Copy => {
                if desktop::copy_files(&done) {
                    kv("Copied", if cfg!(windows) { "paste it with Ctrl+V" } else { "ready to paste" });
                } else {
                    console::print("[yellow]Couldn't copy to the clipboard[/yellow]");
                }
            }
            Next::Preset => {
                if let Some(o) = job.opts().cloned() {
                    ask_save_preset(config, job.source.kind, &o)?;
                }
            }
        }
    }
}

fn print_banner() {
    const LINES: [(&str, &str); 14] = [
        ("", "[accent.bold]RATECAP[/]"),
        ("", "[dim]compress | trim | convert | YouTube | AVCHD date burn-in | bulk[/]"),
        ("", ""),
        ("Single file", "drag in a video, photo or audio file"),
        ("Bulk", "drag in a folder or several files (all or pick)"),
        ("YouTube", "paste a link, playlists too (all or pick)"),
        ("Handycam", "drag in the whole AVCHD folder to convert,"),
        (" ", "compress or burn in the recording date."),
        (" ", "It must contain this folder tree:"),
        (" ", "AVCHD"),
        (" ", "[dim]└───[/]BDMV"),
        (" ", "    [dim]├───[/]CLIPINF"),
        (" ", "    [dim]├───[/]PLAYLIST"),
        (" ", "    [dim]└───[/]STREAM"),
    ];
    let lines: Vec<String> = LINES.iter().map(|(label, text)| {
        if label.is_empty() { text.to_string() } else { format!("[accent.bold]{label:<11}[/]  {text}") }
    }).collect();
    let len = |l: &str| console::render_as(l, false).chars().count();
    let width = lines.iter().map(|l| len(l)).max().unwrap_or(0);
    if console::width() < width + 6 {
        console::print("[accent.bold]RATECAP[/]");
        return;
    }
    let edge = "─".repeat(width + 4);
    console::print(&format!("[accent]╭{edge}╮[/]"));
    for line in &lines {
        console::print(&format!("[accent]│[/]  {line}{}  [accent]│[/]", " ".repeat(width - len(line))));
    }
    console::print(&format!("[accent]╰{edge}╯[/]"));
}

/// The normal, menu-driven program. `given`: files, folders or a link it was started with.
pub fn interactive(given: &[String]) -> Result<i32> {
    if !check_ffmpeg() {
        return Ok(1);
    }
    print_banner();
    let mut config = load_config();
    let mut given = given.to_vec();
    loop {
        let mut src = ask_source(&mut config, &std::mem::take(&mut given))?;
        read_dates(&mut src);
        pick_files(&mut src)?;
        let Some(mut job) = ask_job(src, &mut config)? else { continue };
        let outcome = process(&job)?;
        if !finish_menu(&mut job, outcome, &mut config)? {
            console::print("[dim]Goodbye![/dim]");
            return Ok(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dragged_in_paths() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, "").unwrap();
            p.to_string_lossy().into_owned()
        };
        let (a, b) = (make("a b.mp4"), make("c.mp4"));
        assert_eq!(split_paths(&format!("\"{a}\" {b}")), [a.clone(), b]);
        assert_eq!(split_paths(&format!(" \"{a}\" ")), [a.clone()]);
        assert_eq!(split_paths(&a), [a]);
        assert_eq!(split_paths("no such file.mp4"), ["no such file.mp4"]);
        assert_eq!(split_paths("  "), [""]);
    }
}
