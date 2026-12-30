//! The trim screen: a picture, a timeline and keys to pick the part of a clip to keep.
//!
//! `trim_screen` starts it. `State` is the keys, text and timeline, `Pictures` fetches frames in the background, `Painter`
//! turns them into sixel or half-block text, `Player` runs ffplay. Only the screen's own thread writes to the terminal,
//! and it never starts a program: that can take a second on Windows.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{IsTerminal, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::Value;
use unicode_width::UnicodeWidthChar;

use crate::common::{file_size, fmt_duration, fmt_size, name_of, parse_time, which};
use crate::console::{ACCENT, GOOD};
use crate::ffmpeg::Program;
use crate::media::{self, Info};
use crate::types::{Error, Rate, Result, Trim};

const MIN_COLUMNS: u16 = 50;
const MIN_ROWS: u16 = 14;
/// The cursor counts as standing still after this long.
const SETTLE: Duration = Duration::from_millis(150);
/// First quick round, only keyframes.
const MAX_PREVIEWS: usize = 200;
/// Second round, evenly spread.
const MAX_EXACT_PREVIEWS: usize = 1000;
/// Pixels in a clip that is still worth decoding completely for that.
const READ_ALL_BELOW: f64 = 1920.0 * 1080.0 * 30.0 * 600.0;
// Starting ffmpeg can take a second on Windows (a virus scanner reading the whole program), so it is started rarely, never
// while something waits for it, and enough frames are kept around the cursor to hold a key down through such a second.
/// Frames kept ready on both sides of the cursor.
const MARGIN: i64 = 60;
/// How many are fetched at once when going back.
const BACK_RUN: i64 = 120;
const MAX_NEAR: usize = 300;
/// Longer than this many seconds: jump through the file instead of reading all of it.
const SEEK_ABOVE: f64 = 900.0;
/// What [ and ] play.
const CHECK_SECONDS: f64 = 2.0;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A position with hundredths, enough to tell single frames apart: 1:23.45
fn clock(sec: f64) -> String {
    let hundredths = (sec * 100.0).round().max(0.0) as u64;
    format!("{}.{:02}", fmt_duration((hundredths / 100) as f64), hundredths % 100)
}

// ──────────────────────────────────────────────────────────────────────────────
// WHAT THE TERMINAL CAN SHOW
// ──────────────────────────────────────────────────────────────────────────────

/// Whether this is a real terminal that is big enough and understands the usual control codes.
pub fn screen_works() -> bool {
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return false;
    }
    match crossterm::terminal::size() {
        Ok((columns, rows)) if columns >= MIN_COLUMNS && rows >= MIN_ROWS => {}
        _ => return false,
    }
    #[cfg(windows)]
    {
        crossterm::ansi_support::supports_ansi()
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("TERM").is_none_or(|t| t != "dumb")
    }
}

/// Send a control code that the terminal answers as if the answer was typed, and read up to `end`.
/// Raw mode has to be on, and nothing else may be reading the keyboard.
fn ask_terminal(question: &str, end: char, timeout: Duration) -> String {
    let mut out = std::io::stdout();
    if out.write_all(question.as_bytes()).and_then(|_| out.flush()).is_err() {
        return String::new();
    }
    read_answer(end, Instant::now() + timeout)
}

#[cfg(windows)]
fn read_answer(end: char, stop_at: Instant) -> String {
    extern "C" {
        fn _kbhit() -> std::ffi::c_int;
        fn _getwch() -> u16;
    }
    let mut answer = String::new();
    while Instant::now() < stop_at && !answer.ends_with(end) {
        // SAFETY: console functions of the C runtime without arguments. _getwch only runs when a key is there.
        if unsafe { _kbhit() } != 0 {
            answer.push(char::from_u32(unsafe { _getwch() } as u32).unwrap_or('?'));
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    answer
}

#[cfg(unix)]
fn read_answer(end: char, stop_at: Instant) -> String {
    use std::os::fd::FromRawFd;
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    type Count = std::ffi::c_ulong;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    type Count = std::ffi::c_uint;
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: Count, timeout: i32) -> i32;
    }
    // not std's stdin: that one reads ahead, and what it keeps would be lost for the keys
    // SAFETY: file descriptor 0 stays open, ManuallyDrop keeps it from being closed here
    let mut input = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(0) });
    let mut answer = String::new();
    while !answer.ends_with(end) {
        let left = stop_at.saturating_duration_since(Instant::now()).as_millis() as i32;
        let mut fd = PollFd { fd: 0, events: 1 /* POLLIN */, revents: 0 };
        // SAFETY: one valid entry
        if unsafe { poll(&mut fd, 1, left) } <= 0 {
            break;
        }
        let mut byte = [0u8];
        if !matches!(input.read(&mut byte), Ok(1)) {
            break;
        }
        answer.push(byte[0] as char);
    }
    answer
}

/// The (width, height) of a character in pixels if the terminal says it can show sixel pictures, else None.
/// `usual` is for terminals that don't say the size: Windows Terminal always uses 10x20 for pictures.
fn parse_graphics(answer: &str, usual: (u32, u32)) -> Option<(u32, u32)> {
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit() || b == b';');
    let features = answer.split("\x1b[?").skip(1)
        .find_map(|part| part.split_once('c').map(|x| x.0).filter(|list| digits(list)))?;
    if !features.split(';').skip(1).any(|f| f == "4") {
        return None;
    }
    let cell = answer.split("\x1b[6;").skip(1).find_map(|part| {
        let (h, w) = part.split_once('t')?.0.split_once(';')?;
        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
    });
    Some(cell.filter(|(w, h)| *w > 0 && *h > 0).unwrap_or(usual))
}

/// The size of a character going by the window size, where the system knows that (not on Windows).
fn window_cell() -> (u32, u32) {
    match crossterm::terminal::window_size() {
        Ok(s) if s.columns > 0 && s.rows > 0 && s.width >= s.columns && s.height >= s.rows => {
            ((s.width / s.columns) as u32, (s.height / s.rows) as u32)
        }
        _ => (10, 20),
    }
}

fn sixel_cell() -> Option<(u32, u32)> {
    // the second question is answered by every terminal, so there is no waiting for one that ignores the first
    let answer = ask_terminal("\x1b[16t\x1b[c", 'c', Duration::from_millis(500));
    parse_graphics(&answer, window_cell())
}

// ──────────────────────────────────────────────────────────────────────────────
// PICTURES
// ──────────────────────────────────────────────────────────────────────────────

/// Width and height the way a player shows it: upright phone videos turned, wide pixels stretched.
fn display_size(v: &Value) -> (f64, f64) {
    let w = (media::int(v, "width").unwrap_or(16) as f64 * media::sar_factor(v)).max(1.0);
    let h = media::int(v, "height").unwrap_or(9).max(1) as f64;
    let turn = v["side_data_list"].as_array()
        .and_then(|all| all.iter().find(|d| d.get("rotation").is_some()))
        .and_then(|d| media::number(d, "rotation"))
        .unwrap_or(0.0);
    if turn.abs().round() as i64 % 180 == 90 { (h, w) } else { (w, h) }
}

struct Frame {
    /// palette indexes and then the palette (BGRA), or rgb24 for the half blocks
    data: Vec<u8>,
    w: usize,
    h: usize,
    /// every pixel is shown this many times as large
    zoom: usize,
    indexed: bool,
}

impl Frame {
    /// Half the resolution at the same size on screen, that is drawn a lot faster. None if it already is like that.
    fn rough(&self) -> Option<Frame> {
        if self.zoom > 1 || !self.indexed {
            return None;
        }
        let (w, h) = (self.w, self.h);
        let palette = &self.data[w * h..];
        // colors that are nearly the same become one: fewer colors, less to draw
        let mut similar = HashMap::new();
        let mut merge = [0u8; 256];
        for (i, color) in palette.chunks_exact(4).take(256).enumerate() {
            merge[i] = *similar.entry((color[0] >> 3, color[1] >> 3, color[2] >> 3)).or_insert(i as u8);
        }
        let mut data = Vec::with_capacity(w / 2 * (h / 2) + palette.len());
        for y in 0..h / 2 {
            let row = &self.data[2 * y * w..(2 * y + 1) * w];
            data.extend((0..w / 2).map(|x| merge[row[2 * x] as usize]));
        }
        data.extend_from_slice(palette);
        Some(Frame { data, w: w / 2, h: h / 2, zoom: 2, indexed: true })
    }
}

/// `count` times the same sixel character.
fn run_of(out: &mut String, count: usize, c: char) {
    if count >= 4 {
        let _ = write!(out, "!{count}{c}");
    } else {
        out.extend(std::iter::repeat_n(c, count));
    }
}

/// A frame as sixel text: bands of 6 rows, and in each band a line of characters per color.
fn sixel(frame: &Frame) -> String {
    let (w, h, zoom) = (frame.w, frame.h, frame.zoom);
    let (pixels, palette) = frame.data.split_at(w * h);
    let dot = (1u8 << zoom) - 1;
    let mut out = String::with_capacity(w * h);
    let _ = write!(out, "\x1bP0;0;0q\"1;1;{};{}", w * zoom, h * zoom);
    let mut there = [false; 256];
    pixels.iter().for_each(|&p| there[p as usize] = true);
    for i in (0..256).filter(|&i| there[i]) {
        let percent = |k: usize| (palette[i * 4 + k] as f64 / 2.55).round();
        let _ = write!(out, "#{i};2;{};{};{}", percent(2), percent(1), percent(0));
    }
    let mut bits = vec![0u8; 256 * w];          // for every color the six dots of each column in this band
    let mut end = [0usize; 256];                // behind the last column a color is in, 0 when it isn't in this band
    let rows = 6 / zoom;
    for band in pixels.chunks(w * rows) {
        for (n, row) in band.chunks(w).enumerate() {
            let value = dot << (n * zoom);
            for (x, &color) in row.iter().enumerate() {
                let color = color as usize;
                bits[color * w + x] |= value;
                end[color] = end[color].max(x + 1);
            }
        }
        for color in 0..256 {
            if end[color] == 0 {
                continue;
            }
            let _ = write!(out, "#{color}");
            let line = &mut bits[color * w..color * w + end[color]];
            let (mut last, mut count) = (line[0], 0);
            for &value in line.iter() {
                if value != last {
                    run_of(&mut out, count * zoom, (last + 63) as char);
                    (last, count) = (value, 0);
                }
                count += 1;
            }
            run_of(&mut out, count * zoom, (last + 63) as char);
            out.push('$');
            line.fill(0);
            end[color] = 0;
        }
        out.push('-');
    }
    out.push_str("\x1b\\");
    out
}

/// An rgb24 frame as text: every character is two pixels, one above the other.
fn half_blocks(frame: &Frame, row: usize, col: usize) -> String {
    let (data, w, h) = (&frame.data, frame.w, frame.h);
    let mut out = String::new();
    for y in (0..h.saturating_sub(1)).step_by(2) {
        let _ = write!(out, "\x1b[{};{col}H", row + y / 2);
        let mut last = None;
        for x in 0..w {
            let (a, b) = ((y * w + x) * 3, ((y + 1) * w + x) * 3);
            let pair = [data[a], data[a + 1], data[a + 2], data[b], data[b + 1], data[b + 2]];
            if last != Some(pair) {
                let [r, g, bl, r2, g2, b2] = pair;
                let _ = write!(out, "\x1b[38;2;{r};{g};{bl};48;2;{r2};{g2};{b2}m");
                last = Some(pair);
            }
            out.push('\u{2580}');
        }
        out.push_str("\x1b[0m");
    }
    out
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Purpose {
    Previews,
    Near,
}

/// A started ffmpeg or ffplay that other threads can stop.
struct Proc {
    child: Mutex<Program>,
    killed: AtomicBool,
}

impl Proc {
    fn new(child: Program) -> Arc<Proc> {
        Arc::new(Proc { child: Mutex::new(child), killed: AtomicBool::new(false) })
    }

    fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        lock(&self.child).kill();
    }

    /// Wait for the end, true if it went well. The lock is not held in between, so it can still be killed.
    fn wait(&self) -> bool {
        loop {
            match lock(&self.child).try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {}
                Err(_) => return false,
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// What the threads of `Pictures` share.
struct Store {
    /// (width, height) on screen in pixels, set once the window size is known
    size: (usize, usize),
    /// (time, frame) from all over the clip, in the order they arrived
    previews: Vec<(f64, Arc<Frame>)>,
    /// by frame number, around the cursor
    near: HashMap<i64, Arc<Frame>>,
    /// numbers that ffmpeg has no frame for, like after the end
    tried: HashSet<i64>,
    want: Option<i64>,
    jumped: bool,
    direction: i64,
    /// the numbers that are on their way into `near`
    coming: Range<i64>,
    /// ...but the cursor went somewhere else
    cancelled: bool,
    /// goes up when the size changes: what older threads still bring in is dropped
    generation: u64,
    procs: HashMap<u64, (Purpose, Arc<Proc>)>,
    next_proc: u64,
}

struct Source {
    path: PathBuf,
    v: Value,
    duration: f64,
    cell: Option<(u32, u32)>,
    fps: Rate,
    /// the last frame number there is
    last: i64,
    store: Mutex<Store>,
    wake: Condvar,
    changed: Box<dyn Fn() + Send + Sync>,
}

/// The frames of one ffmpeg run, one after the other.
struct Frames<'a> {
    source: &'a Source,
    id: u64,
    proc: Arc<Proc>,
    out: std::process::ChildStdout,
    w: usize,
    h: usize,
    zoom: usize,
}

impl Iterator for Frames<'_> {
    type Item = Frame;

    fn next(&mut self) -> Option<Frame> {
        let indexed = self.source.cell.is_some();
        let length = if indexed { self.w * self.h + 1024 } else { self.w * self.h * 3 };
        let mut data = vec![0; length];
        self.out.read_exact(&mut data).ok()?;
        Some(Frame { data, w: self.w, h: self.h, zoom: self.zoom, indexed })
    }
}

impl Drop for Frames<'_> {
    fn drop(&mut self) {
        self.proc.kill();
        self.proc.wait();
        lock(&self.source.store).procs.remove(&self.id);
    }
}

/// What to do for the frames around the cursor.
#[derive(Debug, PartialEq)]
enum Job {
    /// from an ffmpeg that is there already, which frame comes next
    Read(i64),
    /// start a new one here
    Ahead(i64),
    /// start one for these, first and last
    Back(i64, i64),
}

/// The order to jump through a long file in: a few from all over first, then the gaps in between.
fn spread_order(count: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by_key(|&n| (std::cmp::Reverse(if n == 0 { count } else { n & n.wrapping_neg() }), n));
    order
}

impl Source {
    fn next_job(&self, s: &Store, position: Option<i64>) -> Option<Job> {
        let n = s.want?;
        let gap = |k: &i64| (0..=self.last).contains(k) && !s.near.contains_key(k) && !s.tried.contains(k);
        let ahead = (n..n + MARGIN).find(gap);
        let behind = (n - MARGIN + 1..=n).rev().find(gap);
        let back = behind.map(|b| Job::Back((b - BACK_RUN + 1).max(0), b));
        let Some(ahead) = ahead else { return back };
        if back.is_some() && s.direction < 0 {
            return back;
        }
        match position {
            Some(p) if p <= ahead && ahead < p + MARGIN => Some(Job::Read(p)),
            _ => Some(Job::Ahead(if ahead == n { (n - 15).max(0) } else { ahead })),
        }
    }

    fn stale(&self, generation: u64) -> bool {
        lock(&self.store).generation != generation || crate::ffmpeg::cancelled()
    }

    /// Start an ffmpeg for these arguments. This can take a second, so never call it on the screen's thread.
    #[allow(clippy::too_many_arguments)]
    fn frames(&self, purpose: Purpose, generation: u64, size: (usize, usize), before: &[String], after: &[String], first: &str)
              -> Option<Frames<'_>> {
        if self.stale(generation) {
            return None;
        }
        let zoom = if self.cell.is_some() && purpose == Purpose::Previews { 2 } else { 1 };
        let (w, h) = ((size.0 / zoom).max(1), (size.1 / zoom).max(1));
        let mut filters = format!("{first}scale={w}:{h}");
        if media::hdr_name(&self.v).is_some() && crate::ffmpeg::has_filter("zscale") && crate::ffmpeg::has_filter("tonemap") {
            filters.push(',');
            filters += &crate::compress::tonemap_filters(&self.v).join(",");
        }
        if self.cell.is_some() {
            let colors = if zoom > 1 { 64 } else { 128 };
            let _ = write!(filters, ",split[a][b];[a]palettegen=max_colors={colors}:stats_mode=single\
                                     :reserve_transparent=0[p];[b][p]paletteuse=new=1:dither=none");
        }
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", "quiet"]).args(before).arg("-i").arg(&self.path)
            .arg("-map").arg(format!("0:{}", media::int(&self.v, "index").unwrap_or(0)))
            .arg("-vf").arg(filters).args(after)
            .args(["-fps_mode", "passthrough", "-pix_fmt", if self.cell.is_some() { "pal8" } else { "rgb24" }])
            .args(["-f", "rawvideo", "-"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        if purpose == Purpose::Previews {
            std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0000_4000);     // below normal priority
        }
        let mut child = Program::start(&mut cmd).ok()?;          // not while holding the lock, because this is what can take a second
        let out = child.stdout.take()?;
        let proc = Proc::new(child);
        let mut s = lock(&self.store);
        let id = s.next_proc;
        s.next_proc += 1;
        s.procs.insert(id, (purpose, proc.clone()));
        if generation != s.generation || purpose == Purpose::Near && s.cancelled {
            proc.kill();
        }
        drop(s);
        Some(Frames { source: self, id, proc, out, w, h, zoom })
    }

    // ── previews ──

    fn keep_preview(&self, t: f64, frame: Arc<Frame>, generation: u64, replaces: &[f64]) -> bool {
        let useful = {
            let mut s = lock(&self.store);
            if generation != s.generation {
                return false;
            }
            s.previews.retain(|(old, _)| *old == t || !replaces.contains(old));
            match s.previews.iter_mut().find(|(old, _)| *old == t) {
                Some(slot) => slot.1 = frame,
                None => s.previews.push((t, frame)),
            }
            s.want.is_none_or(|n| !s.near.contains_key(&n) && (t - n as f64 / self.fps.f64()).abs() < 10.0)
        };
        if useful {
            (self.changed)();
        }
        true
    }

    /// Read through the clip and keep a preview every `step` seconds, in place of the older ones there. Returns how many
    /// different ones there were.
    fn spread(&self, generation: u64, size: (usize, usize), step: f64, before: &[String]) -> usize {
        let mut older: Vec<f64> = lock(&self.store).previews.iter().map(|p| p.0).collect();
        older.sort_by(|a, b| b.total_cmp(a));
        let filter = format!("fps={:.6}:start_time=0,", 1.0 / step);
        let Some(run) = self.frames(Purpose::Previews, generation, size, before, &[], &filter) else { return 0 };
        let (mut last, mut different): (Option<Arc<Frame>>, usize) = (None, 0);
        for (n, frame) in run.enumerate() {
            let t = n as f64 * step;
            let frame = match &last {
                Some(l) if l.data == frame.data => l.clone(),           // the same keyframe again: don't store it twice
                _ => {
                    different += 1;
                    let new = Arc::new(frame);
                    last = Some(new.clone());
                    new
                }
            };
            let mut replaces = Vec::new();
            while older.last().is_some_and(|&old| old <= t) {
                replaces.extend(older.pop());
            }
            if t > self.duration || !self.keep_preview(t, frame, generation, &replaces) {
                break;
            }
        }
        different
    }

    fn load_previews(&self, generation: u64, size: (usize, usize)) {
        let keyframes = ["-skip_frame".to_string(), "nokey".to_string()];
        if self.duration > SEEK_ABOVE {
            let count = MAX_PREVIEWS / 2;
            for n in spread_order(count) {
                let t = n as f64 * self.duration / count as f64;
                let mut before = keyframes.to_vec();
                before.extend(["-noaccurate_seek".into(), "-ss".into(), format!("{t:.3}")]);
                let one = ["-frames:v".to_string(), "1".to_string()];
                if let Some(mut run) = self.frames(Purpose::Previews, generation, size, &before, &one, "") {
                    if let Some(frame) = run.next() {
                        self.keep_preview(t, Arc::new(frame), generation, &[]);
                    }
                }
                if self.stale(generation) {
                    return;
                }
            }
            return;
        }
        let mut found = 0;
        if self.duration > 30.0 {           // only the keyframes is much faster, but some clips hardly have any
            found = self.spread(generation, size, (self.duration / MAX_PREVIEWS as f64).max(0.5), &keyframes);
        }
        let (w, h) = media::size_of(&self.v);
        let pixels = w as f64 * h as f64 * self.fps.f64() * self.duration;
        if !self.stale(generation) && (pixels < READ_ALL_BELOW || (found as f64) < self.duration / 20.0) {
            self.spread(generation, size, (self.duration / MAX_EXACT_PREVIEWS as f64).max(0.1), &[]);
        }
    }

    // ── every frame around the cursor ──

    fn run(&self, generation: u64, size: (usize, usize), first: i64, count: Option<i64>) -> Option<Frames<'_>> {
        let start = format!("{:.6}", first as f64 * self.fps.den as f64 / self.fps.num as f64);
        let after = count.map(|c| vec!["-frames:v".to_string(), c.to_string()]).unwrap_or_default();
        self.frames(Purpose::Near, generation, size, &["-ss".to_string(), start], &after,
                    &format!("fps={}:start_time=0,", self.fps))
    }

    fn load_near(&self, generation: u64, size: (usize, usize)) {
        // an ffmpeg that waits to be read further, and which frame comes next
        let mut stream: Option<(Frames<'_>, i64)> = None;
        loop {
            // one that was stopped because the cursor went away has nothing more to say
            if stream.as_ref().is_some_and(|(run, _)| run.proc.killed.load(Ordering::SeqCst)) {
                stream = None;
            }
            let position = stream.as_ref().map(|x| x.1);
            let job = {
                let s = lock(&self.store);
                let mut s = self.wake.wait_while(s, |s| s.generation == generation && self.next_job(s, position).is_none())
                    .unwrap_or_else(|e| e.into_inner());
                if s.generation != generation {
                    break;
                }
                let Some(job) = self.next_job(&s, position) else { continue };
                if !matches!(job, Job::Read(_)) && s.jumped {
                    let n = s.want;
                    let (again, waited) = self.wake
                        .wait_timeout_while(s, SETTLE, |s| s.generation == generation && s.want == n)
                        .unwrap_or_else(|e| e.into_inner());
                    if !waited.timed_out() {
                        continue;                       // still jumping around
                    }
                    s = again;
                }
                s.cancelled = false;
                s.coming = match job {
                    Job::Back(first, last) => first..last + 1,
                    Job::Read(first) | Job::Ahead(first) => first..first + 2 * MARGIN,
                };
                job
            };
            match job {
                Job::Back(first, last) => {
                    let mut k = first;
                    if let Some(run) = self.run(generation, size, k, Some(last + 1 - k)) {
                        for frame in run {
                            if !self.keep_near(k, frame, generation) {
                                break;
                            }
                            k += 1;
                        }
                    }
                    self.finished(k, last + 1, generation);
                    continue;
                }
                Job::Ahead(first) => {
                    stream = None;
                    match self.run(generation, size, first, None) {
                        Some(run) => stream = Some((run, first)),
                        None => {
                            self.finished(first, self.last + 1, generation);
                            continue;
                        }
                    }
                }
                Job::Read(_) => {}
            }
            let Some((run, position)) = stream.as_mut() else { continue };
            if run.next().is_some_and(|frame| self.keep_near(*position, frame, generation)) {
                *position += 1;
            } else {
                self.finished(*position, self.last + 1, generation);
                stream = None;
            }
        }
    }

    fn keep_near(&self, k: i64, frame: Frame, generation: u64) -> bool {
        let wanted = {
            let mut s = lock(&self.store);
            if generation != s.generation || s.cancelled {
                return false;
            }
            s.near.insert(k, Arc::new(frame));
            if s.near.len() > MAX_NEAR {
                let want = s.want.unwrap_or(k);
                if let Some(&far) = s.near.keys().max_by_key(|&&x| (x - want).abs()) {
                    s.near.remove(&far);
                }
            }
            s.want == Some(k)
        };
        if wanted {
            (self.changed)();
        }
        true
    }

    /// ffmpeg has stopped at `first`. If that was before `end` and not our doing, there are no more: don't ask again.
    fn finished(&self, first: i64, end: i64, generation: u64) {
        let mut s = lock(&self.store);
        if generation == s.generation {
            if !s.cancelled {
                s.tried.extend(first..end);
            }
            s.coming = 0..0;
        }
    }
}

/// Fetches frames in the background: previews from all over the clip, to have something to show while the cursor moves
/// far, and every single frame close to the cursor.
struct Pictures {
    source: Arc<Source>,
    threads: Vec<JoinHandle<()>>,
}

impl Pictures {
    fn new(path: &Path, v: &Value, duration: f64, cell: Option<(u32, u32)>, changed: impl Fn() + Send + Sync + 'static) -> Pictures {
        let fps = media::get_fps(v);
        let store = Store {
            size: (0, 0), previews: Vec::new(), near: HashMap::new(), tried: HashSet::new(), want: None, jumped: true,
            direction: 1, coming: 0..0, cancelled: false, generation: 0, procs: HashMap::new(), next_proc: 0,
        };
        let source = Source {
            path: path.to_path_buf(), v: v.clone(), duration, cell, fps, last: (duration * fps.f64()) as i64,
            store: Mutex::new(store), wake: Condvar::new(), changed: Box::new(changed),
        };
        Pictures { source: Arc::new(source), threads: Vec::new() }
    }

    /// Choose the picture size for this much room and return how many (columns, rows) it covers.
    fn fit(&mut self, columns: usize, rows: usize) -> (usize, usize) {
        let (cw, ch) = self.source.cell.map_or((1, 2), |(w, h)| (w as usize, h as usize));
        let (dw, dh) = display_size(&self.source.v);
        let (mut room_w, mut room_h) = (columns * cw, rows * ch);
        if self.source.cell.is_some() {
            (room_w, room_h) = (room_w.min(640), room_h.min(480));
        } else {
            room_w = room_w.min(120);
        }
        let k = (room_w as f64 / dw).min(room_h as f64 / dh);
        let even = |x: f64| (x as usize / 2 * 2).max(2);
        let size = (even(dw * k), even(dh * k));
        if size != lock(&self.source.store).size {
            self.restart(size);
        }
        (size.0.div_ceil(cw), size.1.div_ceil(ch))
    }

    fn restart(&mut self, size: (usize, usize)) {
        let generation = {
            let mut s = lock(&self.source.store);
            s.size = size;
            s.generation += 1;
            s.previews.clear();
            s.near.clear();
            s.tried.clear();
            s.coming = 0..0;
            s.jumped = true;
            s.cancelled = false;
            s.procs.values().for_each(|(_, p)| p.kill());
            self.source.wake.notify_all();
            s.generation
        };
        self.threads.retain(|t| !t.is_finished());
        for near in [true, false] {
            let source = self.source.clone();
            self.threads.push(std::thread::spawn(move || {
                if near {
                    source.load_near(generation, size);
                } else {
                    source.load_previews(generation, size);
                }
            }));
        }
    }

    /// Stop every ffmpeg and wait until they are gone.
    fn close(&mut self) {
        {
            let mut s = lock(&self.source.store);
            s.generation += 1;
            s.procs.values().for_each(|(_, p)| p.kill());
            self.source.wake.notify_all();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }

    /// The best picture there is right now for frame number n. With `fetch` better ones are on their way.
    fn at(&self, n: i64, fetch: bool) -> Option<Arc<Frame>> {
        let mut s = lock(&self.source.store);
        if fetch && Some(n) != s.want {
            let step = s.want.map_or(MARGIN, |want| n - want);
            s.jumped = step.abs() > 3;
            s.direction = if s.jumped || step > 0 { 1 } else { -1 };
            s.want = Some(n);
            if !s.coming.is_empty() && !s.near.contains_key(&n) && !s.coming.contains(&n) {
                s.cancelled = true;
                s.coming = 0..0;
                s.procs.values().filter(|(purpose, _)| *purpose == Purpose::Near).for_each(|(_, p)| p.kill());
            }
            self.source.wake.notify_all();
        }
        if let Some(frame) = s.near.get(&n) {
            return Some(frame.clone());
        }
        let fps = self.source.fps.f64();
        let near = s.near.iter().map(|(&k, f)| ((k - n).abs() as f64 / fps, f));
        let previews = s.previews.iter().map(|(t, f)| ((t - n as f64 / fps).abs(), f));
        near.chain(previews).min_by(|a, b| a.0.total_cmp(&b.0)).map(|x| x.1.clone())
    }
}

impl Drop for Pictures {
    fn drop(&mut self) {
        self.close();
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// PLAYING
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Playing {
    proc: Option<Arc<Proc>>,
    playing: bool,
    failed: bool,
    /// goes up with every play and stop
    turn: u64,
}

/// Where ffplay is (seconds into the clip), None when it has ended. With the turn it belongs to.
type Moved = Arc<dyn Fn(u64, Option<f64>) + Send + Sync>;

/// Plays a part of the clip over and over in an ffplay window, and says where it is.
struct Player {
    path: PathBuf,
    v: Option<Value>,
    /// camcorder clips don't start at 0
    offset: f64,
    moved: Moved,
    state: Arc<Mutex<Playing>>,
    threads: Vec<JoinHandle<()>>,
}

impl Player {
    fn new(path: &Path, info: &Info, v: Option<&Value>, moved: Moved) -> Player {
        Player {
            path: path.to_path_buf(), v: v.cloned(), offset: media::number(&info["format"], "start_time").unwrap_or(0.0), moved,
            state: Default::default(), threads: Vec::new(),
        }
    }

    fn command(&self, start: f64, end: f64) -> Vec<OsString> {
        // ffplay can only jump to a keyframe, often seconds too early. The filters throw away what comes before the start.
        let first = (start + self.offset - 0.001).max(0.0);
        let mut cmd: Vec<OsString> = Vec::new();
        let mut add = |words: &[&str]| cmd.extend(words.iter().map(OsString::from));
        add(&["-hide_banner", "-loglevel", "error", "-stats", "-ss", &format!("{start:.6}")]);
        add(&["-t", &format!("{:.6}", end - start), "-loop", "0", "-af", &format!("atrim=start={first:.6}")]);
        add(&["-window_title", &format!("ratecap: {} to {}", clock(start), clock(end))]);
        match &self.v {
            None => add(&["-vn", "-showmode", "waves", "-x", "640", "-y", "200"]),
            Some(v) => {
                let (w, h) = display_size(v);
                let k = 1f64.min(854.0 / w).min(600.0 / h);
                let (w, h) = ((w * k) as i32, (h * k) as i32);
                add(&["-vf", &format!("select='gte(t,{first:.6})'"), "-x", &w.to_string(), "-y", &h.to_string()]);
                if let Some((left, top)) = crate::desktop::beside_active_window(w) {
                    add(&["-left", &left.to_string(), "-top", &top.to_string()]);
                }
            }
        }
        add(&["-alwaysontop", "-sn"]);
        cmd.push(self.path.clone().into_os_string());
        cmd
    }

    fn play(&mut self, start: f64, end: f64) {
        self.stop();
        let turn = {
            let mut s = lock(&self.state);
            (s.playing, s.failed) = (true, false);
            s.turn
        };
        let (cmd, state, moved, offset) = (self.command(start, end), self.state.clone(), self.moved.clone(), self.offset);
        self.threads.retain(|t| !t.is_finished());
        // in the background, because starting ffplay can take a second as well
        self.threads.push(std::thread::spawn(move || follow(cmd, turn, (start, end), offset, &state, &moved)));
    }

    fn stop(&mut self) {
        let proc = {
            let mut s = lock(&self.state);
            s.turn += 1;
            s.playing = false;
            s.proc.take()
        };
        if let Some(p) = proc {
            p.kill();
        }
    }

    fn close(&mut self) {
        self.stop();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }

    /// (playing, failed, turn)
    fn status(&self) -> (bool, bool, u64) {
        let s = lock(&self.state);
        (s.playing, s.failed, s.turn)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.close();
    }
}

/// Start ffplay and pass on the position it keeps printing: "  12.34 A-V: 0.001 ..."
fn follow(cmd: Vec<OsString>, turn: u64, part: (f64, f64), offset: f64, state: &Mutex<Playing>, moved: &Moved) {
    if lock(state).turn != turn {
        return;
    }
    let mut child = Program::start(Command::new("ffplay").args(cmd).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped())).ok();
    let stderr = child.as_mut().and_then(|c| c.stderr.take());
    let proc = child.map(Proc::new);
    if let Some(p) = &proc {
        let mut s = lock(state);
        if s.turn == turn {
            s.proc = Some(p.clone());
        } else {
            p.kill();                   // stopped while it was starting
        }
    }
    let mut good = false;
    if let (Some(p), Some(mut pipe)) = (proc, stderr) {
        let position = regex::bytes::Regex::new(r"(?-u)([0-9]+\.[0-9]+)\s+(?:A-V|M-V|M-A)").expect("a fixed pattern");
        let mut shown: Option<Instant> = None;
        let mut data = [0u8; 4096];
        while let Ok(n @ 1..) = pipe.read(&mut data) {
            let found = position.captures_iter(&data[..n]).last()
                .and_then(|c| std::str::from_utf8(&c[1]).ok()?.parse::<f64>().ok());
            if let Some(t) = found {
                if shown.is_none_or(|s| s.elapsed() > Duration::from_millis(100)) && lock(state).turn == turn {
                    shown = Some(Instant::now());
                    moved(turn, Some((t - offset).max(part.0).min(part.1)));
                }
            }
        }
        good = p.wait();
    }
    {
        let mut s = lock(state);
        if s.turn == turn {
            (s.playing, s.failed) = (false, !good);
            s.proc = None;
        }
    }
    moved(turn, None);
}

// ──────────────────────────────────────────────────────────────────────────────
// DRAWING
// ──────────────────────────────────────────────────────────────────────────────

/// A picture to put on the screen.
#[derive(Clone)]
struct Painting {
    frame: Arc<Frame>,
    /// whether the rough version is enough
    rough: bool,
    /// (row, column) from 1
    place: (usize, usize),
    /// the window size it is for
    size: (usize, usize),
}

impl Painting {
    fn text(&self) -> String {
        let (row, col) = self.place;
        if !self.frame.indexed {
            return half_blocks(&self.frame, row, col);
        }
        let rough = if self.rough { self.frame.rough() } else { None };
        format!("\x1b[{row};{col}H{}", sixel(rough.as_ref().unwrap_or(&self.frame)))
    }
}

#[derive(Default)]
struct Easel {
    job: Option<Painting>,
    stop: bool,
}

/// Turns frames into text for the terminal in the background. That can take longer than a held-down key needs to
/// repeat, so frames that are outdated before it gets to them are skipped and the timeline never waits for the picture.
struct Painter {
    easel: Arc<(Mutex<Easel>, Condvar)>,
}

impl Painter {
    fn new(show: impl Fn(String, Painting) + Send + 'static) -> Painter {
        let easel: Arc<(Mutex<Easel>, Condvar)> = Default::default();
        let theirs = easel.clone();
        std::thread::spawn(move || loop {
            let job = {
                let s = lock(&theirs.0);
                let mut s = theirs.1.wait_while(s, |s| s.job.is_none() && !s.stop).unwrap_or_else(|e| e.into_inner());
                if s.stop {
                    return;
                }
                s.job.take()
            };
            if let Some(job) = job {
                show(job.text(), job);
            }
        });
        Painter { easel }
    }

    /// None when nothing is to be drawn any more.
    fn paint(&self, job: Option<Painting>) {
        lock(&self.easel.0).job = job;
        self.easel.1.notify_all();
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        lock(&self.easel.0).stop = true;
        self.easel.1.notify_all();
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// THE TIMELINE AND THE KEYS
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
enum Look {
    Plain,
    Title,
    Dim,
    Key,
    Cursor,
    Keep,
    Warn,
}

type Line = Vec<(Look, String)>;

fn span(look: Look, text: impl Into<String>) -> (Look, String) {
    (look, text.into())
}

fn text_width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(1)).sum()
}

/// A line with its colors, cut at `width` columns, and how many columns it takes.
fn styled(line: &Line, width: usize, color: bool) -> (String, usize) {
    let rgb = |(r, g, b): (u8, u8, u8)| format!("38;2;{r};{g};{b}");
    let (mut out, mut used) = (String::new(), 0);
    for (look, text) in line {
        let code = match look {
            Look::Plain => String::new(),
            Look::Title => "1".into(),
            Look::Dim => rgb((0x80, 0x80, 0x80)),
            Look::Key | Look::Cursor => format!("1;{}", rgb(ACCENT)),
            Look::Keep => rgb(GOOD),
            Look::Warn => rgb((0xff, 0xd7, 0x5f)),
        };
        let mut piece = String::new();
        let mut full = false;
        for c in text.chars() {
            let c = if c.is_control() { '?' } else { c };       // file names must not steer the terminal
            let w = c.width().unwrap_or(0);
            if used + w > width {
                full = true;
                break;
            }
            used += w;
            piece.push(c);
        }
        if color && !code.is_empty() && !piece.is_empty() {
            let _ = write!(out, "\x1b[{code}m{piece}\x1b[0m");
        } else {
            out += &piece;
        }
        if full {
            break;
        }
    }
    (out, used)
}

fn thousands(n: f64) -> String {
    let digits = format!("{n:.0}");
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What a key asks the screen to do besides changing the timeline.
#[derive(Debug, PartialEq)]
enum Effect {
    Nothing,
    /// the cursor was moved, which stops the player
    Moved,
    Play(f64, f64),
    Stop,
    Done,
    Back,
    Interrupt,
}

struct State {
    name: String,
    duration: f64,
    fps: f64,
    has_video: bool,
    has_player: bool,
    file_size: u64,
    target: u64,
    start: f64,
    end: f64,
    cursor: f64,
    /// a time being typed
    typed: String,
    moved_at: Option<Instant>,
}

impl State {
    /// `fps` is None for sound files.
    fn new(name: String, duration: f64, fps: Option<f64>, current: Option<Trim>, size: u64, target: u64, has_player: bool) -> State {
        let (start, end) = current.map_or((0.0, duration), |t| (t.start, t.start + t.length));
        State {
            name, duration, fps: fps.unwrap_or(10.0) /* sound moves in steps of 0.1 s */, has_video: fps.is_some(), has_player,
            file_size: size, target, start, end, cursor: start, typed: String::new(), moved_at: None,
        }
    }

    /// The last position there is something to see at.
    fn last(&self) -> f64 {
        self.snap(self.duration - 1.0 / self.fps).max(0.0)
    }

    fn snap(&self, t: f64) -> f64 {
        (t * self.fps).round() / self.fps
    }

    fn frame(&self) -> i64 {
        (self.cursor * self.fps).round() as i64
    }

    fn place_cursor(&mut self, t: f64) {
        self.cursor = self.snap(t).max(0.0).min(self.last());
        self.moved_at = Some(Instant::now());
    }

    fn move_to(&mut self, t: f64) -> Effect {
        self.place_cursor(t);
        Effect::Moved
    }

    fn set_start(&mut self) {
        self.start = self.cursor;
        if self.end <= self.start {
            self.end = self.duration;
        }
    }

    /// The frame on screen is the last one that is kept.
    fn set_end(&mut self) {
        self.end = if self.cursor >= self.last() { self.duration } else { self.cursor + 1.0 / self.fps };
        if self.start >= self.end {
            self.start = 0.0;
        }
    }

    fn play(&self, start: f64, end: f64) -> Effect {
        if self.has_player { Effect::Play(start, end) } else { Effect::Nothing }
    }

    fn type_char(&mut self, c: char) {
        if self.typed.len() < 12 {
            self.typed.push(c);
        }
    }

    fn key(&mut self, key: KeyEvent, playing: bool) -> Effect {
        if key.kind == KeyEventKind::Release {
            return Effect::Nothing;
        }
        // Windows reports AltGr, which many keyboards need for [ and ], as Ctrl+Alt
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let typing = !self.typed.is_empty();
        let frame = 1.0 / self.fps;
        match key.code {
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'c' | 'q' => Effect::Interrupt,
                'h' => {                            // how some terminals send Backspace
                    self.typed.pop();
                    Effect::Nothing
                }
                _ => Effect::Nothing,
            },
            KeyCode::Left => self.move_to(self.cursor - if shift { 10.0 } else { 1.0 }),
            KeyCode::Right => self.move_to(self.cursor + if shift { 10.0 } else { 1.0 }),
            KeyCode::PageDown => self.move_to(self.cursor - 10.0),
            KeyCode::PageUp => self.move_to(self.cursor + 10.0),
            KeyCode::Home => self.move_to(0.0),
            KeyCode::End => self.move_to(self.duration),
            KeyCode::Backspace => {
                self.typed.pop();
                Effect::Nothing
            }
            KeyCode::Enter if typing => match parse_time(&std::mem::take(&mut self.typed)) {
                Some(t) => self.move_to(t),
                None => Effect::Nothing,
            },
            KeyCode::Enter => Effect::Done,
            KeyCode::Esc if typing => {
                self.typed.clear();
                Effect::Nothing
            }
            KeyCode::Esc => Effect::Back,
            KeyCode::Char(c) => match c {
                ',' | '<' => self.move_to(self.cursor - frame),
                '.' | ':' if typing => {
                    self.type_char(c);
                    Effect::Nothing
                }
                '.' | '>' if !typing => self.move_to(self.cursor + frame),
                '0'..='9' => {
                    self.type_char(c);
                    Effect::Nothing
                }
                'i' | 'I' => {
                    self.set_start();
                    Effect::Nothing
                }
                'o' | 'O' => {
                    self.set_end();
                    Effect::Nothing
                }
                'p' | 'P' | ' ' if playing => Effect::Stop,
                'p' | 'P' | ' ' => self.play(self.start, self.end),
                '[' => self.play(self.start, self.end.min(self.start + CHECK_SECONDS)),
                ']' => self.play(self.start.max(self.end - CHECK_SECONDS), self.end),
                _ => Effect::Nothing,
            },
            _ => Effect::Nothing,
        }
    }

    // ── what it looks like ──

    /// (key, what it does) for everything that works right now.
    fn key_help(&self, playing: bool) -> Vec<(&'static str, &'static str)> {
        if !self.typed.is_empty() {
            return vec![("Enter", "go there"), ("Esc", "cancel")];
        }
        self.all_keys(playing)
    }

    fn all_keys(&self, playing: bool) -> Vec<(&'static str, &'static str)> {
        let mut help = vec![("\u{2190}/\u{2192}", "1 second"), ("Shift+\u{2190}/\u{2192}", "10 seconds"),
                            (", .", if self.has_video { "one frame" } else { "0.1 seconds" }), ("0-9", "type a time to go to"),
                            ("I", "start here"), ("O", "end here")];
        if self.has_player {
            help.extend([("P", if playing { "stop" } else { "play this part with sound" }), ("[", "play the first 2 s"),
                         ("]", "play the last 2 s")]);
        }
        help.extend([("Enter", "done"), ("Esc", "back")]);
        help
    }

    fn help_lines(help: &[(&str, &str)], width: usize) -> Vec<Line> {
        let (mut lines, mut line, mut used) = (Vec::new(), Line::new(), 0);
        for (key, text) in help {
            let item = text_width(key) + 1 + text_width(text);
            if !line.is_empty() && used + 3 + item > width.saturating_sub(1) {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            let gap = if line.is_empty() { " " } else { "   " };
            used += gap.len() + item;
            line.extend([span(Look::Plain, gap), span(Look::Key, *key), span(Look::Plain, format!(" {text}"))]);
        }
        lines.push(line);
        lines
    }

    fn timeline(&self, width: usize) -> Line {
        let (left, right) = (" 0:00 ", format!(" {}", fmt_duration(self.duration)));
        let n = width.saturating_sub(left.len() + right.len() + 1).max(10);
        let at = |t: f64| ((t / self.duration * n as f64).max(0.0) as usize).min(n - 1);
        let (a, cursor) = (at(self.start), at(self.cursor));
        let b = at(self.end - 1e-6).max(a);
        let mut out = vec![span(Look::Dim, left)];
        for i in 0..n {
            let (look, c) = if i == cursor {
                (Look::Cursor, '\u{25bc}')
            } else if (a..=b).contains(&i) {
                (Look::Keep, if i == a { '[' } else if i == b { ']' } else { '\u{2588}' })
            } else {
                (Look::Dim, '\u{2500}')
            };
            match out.last_mut() {
                Some((same, text)) if *same == look => text.push(c),
                _ => out.push(span(look, c)),
            }
        }
        out.push(span(Look::Dim, right));
        out
    }

    /// What this part means for the target size.
    fn size_hint(&self) -> String {
        let (length, target) = (self.end - self.start, fmt_size(self.target));
        if self.file_size as f64 * length / self.duration <= self.target as f64 {
            return format!("This part already fits in {target}");
        }
        format!("At {target}: about {} kbps", thousands(self.target as f64 * 8.0 / 1000.0 / length * 0.97))
    }

    fn status(&self, playing: bool, failed: bool) -> Line {
        if !self.typed.is_empty() {
            vec![span(Look::Cursor, format!(" Go to: {}_", self.typed))]
        } else if !self.has_player {
            vec![span(Look::Dim, " To play the part here, install the full FFmpeg build (it comes with ffplay)")]
        } else if failed {
            vec![span(Look::Warn, " ffplay couldn't play this file")]
        } else if playing {
            vec![span(Look::Keep, " Playing"), span(Look::Dim, "   In the player window: "), span(Look::Key, "Space"),
                 span(Look::Dim, " pause   "), span(Look::Key, "Q"), span(Look::Dim, " close")]
        } else {
            vec![span(Look::Dim, format!(" {}", self.size_hint()))]
        }
    }

    /// Everything under the picture, and how many lines to keep free for it: the same while playing or typing, so that the
    /// picture doesn't change its size (which would mean starting ffmpeg again).
    fn below(&self, width: usize, playing: bool, failed: bool) -> (Vec<Line>, usize) {
        let position = vec![
            span(Look::Cursor, format!(" \u{25bc} {}", clock(self.cursor))),
            span(Look::Plain, format!("    Start {}   End {}   ", clock(self.start), clock(self.end))),
            span(Look::Keep, format!("Keeping {}", clock(self.end - self.start))),
        ];
        let mut below = vec![Line::new(), self.timeline(width), Line::new(), position, self.status(playing, failed), Line::new()];
        let reserved = below.len() + State::help_lines(&self.all_keys(false), width).len();
        below.extend(State::help_lines(&self.key_help(playing), width));
        (below, reserved)
    }

    fn title(&self) -> Line {
        let fps = if self.has_video {
            let fps = format!("{:.2}", self.fps);
            format!(" \u{b7} {} fps", fps.trim_end_matches('0').trim_end_matches('.'))
        } else {
            String::new()
        };
        vec![span(Look::Title, format!(" Trim \u{b7} {}", self.name)),
             span(Look::Dim, format!(" \u{b7} {}{fps}", fmt_duration(self.duration)))]
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// THE SCREEN
// ──────────────────────────────────────────────────────────────────────────────

enum Msg {
    Terminal(Event),
    /// pictures arrived
    Changed,
    Moved(u64, Option<f64>),
    Painted(String, Painting, mpsc::Sender<()>),
    NoKeys(String),
}

/// Raw mode and the alternate screen, left again however the screen ends.
struct Terminal;

impl Terminal {
    fn enter() -> Result<Terminal> {
        crossterm::terminal::enable_raw_mode()?;
        let terminal = Terminal;
        crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen, crossterm::cursor::Hide)?;
        Ok(terminal)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::Show, crossterm::terminal::LeaveAlternateScreen);
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// The thread that reads the keys. It is gone when this is dropped, or it would take keys from the next menu.
struct Keys {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Keys {
    fn read(to: mpsc::Sender<Msg>) -> Keys {
        let stop = Arc::new(AtomicBool::new(false));
        let theirs = stop.clone();
        let thread = std::thread::spawn(move || {
            while !theirs.load(Ordering::SeqCst) {
                let event = match crossterm::event::poll(Duration::from_millis(30)) {
                    Ok(true) => crossterm::event::read(),
                    Ok(false) => continue,
                    Err(e) => Err(e),
                };
                let failed = event.is_err();
                let _ = to.send(event.map_or_else(|e| Msg::NoKeys(e.to_string()), Msg::Terminal));
                if failed {
                    break;
                }
            }
        });
        Keys { stop, thread: Some(thread) }
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What has to stay the same for the screen to be changed line by line: (window size, picture place, picture rows).
type Shape = ((usize, usize), Option<(usize, usize)>, usize);

fn window() -> (usize, usize) {
    crossterm::terminal::size().map_or((80, 24), |(w, h)| (w as usize, h as usize))
}

struct TrimScreen {
    state: State,
    pictures: Option<Pictures>,
    player: Player,
    painter: Painter,
    color: bool,
    /// what each line of the terminal shows
    shown: Vec<String>,
    /// when any of it changes everything is drawn again
    shape: Option<Shape>,
    /// the picture that is on screen or being drawn
    asked: Option<Painting>,
    /// when to come back for the sharp picture
    settles: Option<Instant>,
}

impl TrimScreen {
    fn draw(&mut self) -> Result<()> {
        let size = window();
        let (width, height) = size;
        let (playing, failed, _) = self.player.status();
        let (below, reserved) = self.state.below(width, playing, failed);

        let (mut place, mut tall, mut frame) = (None, 0, None);
        let room = height.saturating_sub(2 + reserved);
        if let Some(pictures) = self.pictures.as_mut().filter(|_| room >= 4) {
            let (cols, rows) = pictures.fit(width.saturating_sub(2), room);
            place = Some((3, width.saturating_sub(cols) / 2 + 1));
            tall = rows;
            frame = pictures.at(self.state.frame(), !playing);
        }

        let mut lines = vec![self.state.title(), Line::new()];
        lines.resize(2 + tall, Line::new());
        if place.is_some() && frame.is_none() {
            let text = "Loading the picture...";
            let pad = width.saturating_sub(text.len() + 1) / 2;
            lines[2 + tall / 2] = vec![span(Look::Dim, format!("{}{text}", " ".repeat(pad)))];
        }
        lines.extend(below);

        let mut out = String::new();
        let shape = Some((size, place, tall));
        if self.shape != shape {
            self.shape = shape;
            out.push_str("\x1b[0m\x1b[2J");
            self.shown = vec![String::new(); height];
            self.asked = None;
        }
        for row in 0..height {
            let (text, used) = lines.get(row).map_or_else(Default::default, |line| styled(line, width, self.color));
            if self.shown[row] == text {
                continue;                   // what the picture covers stays empty here, so it is never written over
            }
            let _ = write!(out, "\x1b[{};1H{text}", row + 1);
            if used < width {
                out.push_str("\x1b[K");
            }
            self.shown[row] = text;
            if (2..2 + tall).contains(&row) {
                self.asked = None;          // the picture was written over
            }
        }
        write_out(&out)?;
        self.ask_for_picture(frame, place, size);
        Ok(())
    }

    /// Have the picture drawn into the lines that were left empty for it.
    fn ask_for_picture(&mut self, frame: Option<Arc<Frame>>, place: Option<(usize, usize)>, size: (usize, usize)) {
        self.settles = None;
        let (Some(frame), Some(place)) = (frame, place) else {
            self.asked = None;
            self.painter.paint(None);
            return;
        };
        let still = self.state.moved_at.map_or(SETTLE, |t| t.elapsed());
        let rough = still < SETTLE;
        if rough {                          // come back for the sharp one
            self.settles = Some(Instant::now() + (SETTLE - still) + Duration::from_millis(10));
        }
        if let Some(asked) = &self.asked {
            if Arc::ptr_eq(&asked.frame, &frame) && asked.place == place && asked.size == size && (rough || !asked.rough) {
                return;                     // it's there already, as sharp or sharper
            }
        }
        let job = Painting { frame, rough, place, size };
        self.asked = Some(job.clone());
        self.painter.paint(Some(job));
    }

    /// Some when the screen is finished.
    fn handle(&mut self, msg: Msg) -> Result<Option<Option<(f64, f64)>>> {
        match msg {
            Msg::Terminal(Event::Key(key)) => {
                let playing = self.player.status().0;
                match self.state.key(key, playing) {
                    Effect::Nothing => {}
                    Effect::Moved | Effect::Stop => self.player.stop(),
                    Effect::Play(start, end) => self.player.play(start, end),
                    Effect::Done => return Ok(Some(Some((self.state.start, self.state.end)))),
                    Effect::Back => return Ok(Some(None)),
                    Effect::Interrupt => return Err(Error::Interrupted),
                }
            }
            Msg::Terminal(Event::Resize(..)) => self.shape = None,
            Msg::Terminal(_) | Msg::Changed | Msg::Moved(_, None) => {}
            Msg::Moved(turn, Some(t)) => {
                let (playing, _, now) = self.player.status();
                if playing && turn == now {
                    self.state.place_cursor(t);
                }
            }
            Msg::Painted(text, job, done) => {
                if self.shape.is_some_and(|s| s.0 == job.size && s.1 == Some(job.place)) && window() == job.size {
                    write_out(&format!("\x1b7{text}\x1b8"))?;
                }
                let _ = done.send(());
            }
            Msg::NoKeys(why) => return Err(Error::Other(format!("Could not read the keyboard: {why}"))),
        }
        Ok(None)
    }
}

fn write_out(text: &str) -> Result<()> {
    if !text.is_empty() {
        let mut out = std::io::stdout().lock();
        out.write_all(text.as_bytes())?;
        out.flush()?;
    }
    Ok(())
}

/// Pick a part on the timeline: (start, end) in seconds, or None to leave it as it was.
pub fn trim_screen(path: &Path, info: &Info, duration: f64, current: Option<Trim>, target: u64) -> Result<Option<(f64, f64)>> {
    // dropped from the last to the first: the key reader, then ffmpeg and ffplay, then the terminal is given back
    let _terminal = Terminal::enter()?;
    let v = media::video_stream(info);
    let cell = if v.is_some() { sixel_cell() } else { None };          // before anything else reads the keyboard
    let (send, inbox) = mpsc::channel::<Msg>();

    let pictures = v.map(|v| {
        let to = send.clone();
        Pictures::new(path, v, duration, cell, move || {
            let _ = to.send(Msg::Changed);
        })
    });
    let to = send.clone();
    let player = Player::new(path, info, v, Arc::new(move |turn, t| {
        let _ = to.send(Msg::Moved(turn, t));
    }));
    let to = send.clone();
    let painter = Painter::new(move |text, job| {
        // wait until it is written, so finished pictures never pile up
        let (done, written) = mpsc::channel();
        if to.send(Msg::Painted(text, job, done)).is_ok() {
            let _ = written.recv_timeout(Duration::from_secs(1));
        }
    });
    let fps = v.map(|v| media::get_fps(v).f64());
    let state = State::new(name_of(path), duration, fps, current, file_size(path), target, which("ffplay").is_some());
    let color = std::env::var_os("NO_COLOR").is_none();
    let mut screen =
        TrimScreen { state, pictures, player, painter, color, shown: Vec::new(), shape: None, asked: None, settles: None };
    let _keys = Keys::read(send);

    loop {
        if crate::ffmpeg::cancelled() {
            return Err(Error::Interrupted);
        }
        screen.draw()?;
        let idle = Duration::from_millis(100);
        let pause = screen.settles.map_or(idle, |t| t.saturating_duration_since(Instant::now()).min(idle));
        let Ok(first) = inbox.recv_timeout(pause) else { continue };
        // everything that is waiting before drawing again, so a held key never falls behind
        for msg in std::iter::once(first).chain(inbox.try_iter().take(200)) {
            if let Some(result) = screen.handle(msg)? {
                return Ok(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    const MIB: u64 = 1_048_576;

    fn press(state: &mut State, keys: &str) -> Effect {
        let mut effect = Effect::Nothing;
        for c in keys.chars() {
            let (code, modifiers) = match c {
                '\n' => (KeyCode::Enter, KeyModifiers::NONE),
                '\x1b' => (KeyCode::Esc, KeyModifiers::NONE),
                'R' => (KeyCode::Right, KeyModifiers::NONE),
                'L' => (KeyCode::Left, KeyModifiers::NONE),
                'S' => (KeyCode::Right, KeyModifiers::SHIFT),
                'E' => (KeyCode::End, KeyModifiers::NONE),
                '\x03' => (KeyCode::Char('c'), KeyModifiers::CONTROL),
                c => (KeyCode::Char(c), KeyModifiers::NONE),
            };
            effect = state.key(KeyEvent::new(code, modifiers), false);
        }
        effect
    }

    fn state(current: Option<Trim>, fps: Option<f64>, duration: f64) -> State {
        State::new("a.mp4".into(), duration, fps, current, 3 * MIB, MIB, true)
    }

    #[test]
    fn keys() {
        let cases: &[(&str, f64, f64)] = &[
            ("\n", 0.0, 4.0), ("RiRo\n", 1.0, 2.0 + 1.0 / 30.0), ("iSo\n", 0.0, 4.0), ("...I\n", 0.1, 4.0),
            ("1.5\ni0:03\n,o\n", 1.5, 3.0), ("3\ni1\no\n", 0.0, 1.0 + 1.0 / 30.0), ("1\no2\ni\n", 2.0, 4.0),
            ("ELi\n", 3.0 - 1.0 / 30.0, 4.0), ("9:99:99:9\n\n", 0.0, 4.0),
        ];
        for &(keys, start, end) in cases {
            let mut s = state(None, Some(30.0), 4.0);
            assert_eq!(press(&mut s, keys), Effect::Done, "{keys:?}");
            assert!((s.start - start).abs() < 1e-6 && (s.end - end).abs() < 0.04, "{keys:?}: {} {}", s.start, s.end);
        }
        let mut s = state(None, None, 20.0);
        press(&mut s, "5\ni.o");
        assert!((s.start - 5.0).abs() < 1e-9 && (s.end - 5.2).abs() < 1e-9);
        assert_eq!(press(&mut s, "\x1b"), Effect::Back);
        assert_eq!(press(&mut s, "1\x1b"), Effect::Nothing);
        assert_eq!(press(&mut s, "\x03"), Effect::Interrupt);
        assert_eq!(press(&mut s, " "), Effect::Play(s.start, s.end));
        assert_eq!(press(&mut s, "]"), Effect::Play(s.start, s.end));
        assert_eq!(s.key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), true), Effect::Stop);
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert!(matches!(s.key(KeyEvent::new(KeyCode::Char('['), altgr), false), Effect::Play(..)));
        let release = KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Release);
        assert_eq!(s.key(release, false), Effect::Nothing);
        let mut s = state(Some(Trim { start: 1.0, length: 2.0 }), Some(30.0), 4.0);
        press(&mut s, "i\n");
        assert_eq!((s.start, s.end), (1.0, 3.0));
    }

    fn plain(line: &Line) -> String {
        line.iter().map(|x| x.1.as_str()).collect()
    }

    #[test]
    fn timeline_and_texts() {
        let mut s = state(None, Some(30.0), 4.0);
        (s.start, s.end, s.cursor) = (1.0, 3.0, 2.0);
        let line = plain(&s.timeline(52));
        assert_eq!(line, format!(" 0:00 {}[{}\u{25bc}{}]{} 0:04", "\u{2500}".repeat(10), "\u{2588}".repeat(9),
                                 "\u{2588}".repeat(8), "\u{2500}".repeat(10)));
        for playing in [false, true] {
            let (below, reserved) = s.below(60, playing, false);
            let text: Vec<String> = below.iter().map(plain).collect();
            assert!(below.len() <= reserved && 2 + reserved + 4 <= 24);
            assert!(text.iter().all(|l| text_width(l) <= 60), "{text:?}");
            let all = text.join("\n");
            let p = if playing { "P stop" } else { "P play" };
            for key in ["\u{2190}/\u{2192}", "Shift+", ", .", "0-9", "I start", "O end", p, "[ play", "] play", "Enter done", "Esc back"] {
                assert!(all.contains(key), "{key} {all}");
            }
        }
        let reserved = s.below(60, false, false).1;
        s.typed = "1:2".into();
        assert_eq!(s.below(60, false, false).1, reserved);      // typing must not resize the picture
        assert_eq!(plain(&s.status(false, false)), " Go to: 1:2_");
        assert_eq!(s.key_help(false), [("Enter", "go there"), ("Esc", "cancel")]);
        assert_eq!(plain(&s.title()), " Trim \u{b7} a.mp4 \u{b7} 0:04 \u{b7} 30 fps");
        assert_eq!(clock(83.456), "1:23.46");
    }

    #[test]
    fn size_hint() {
        let mut s = state(None, Some(30.0), 4.0);
        assert_eq!(s.size_hint(), "At 1 MiB: about 2,034 kbps");
        s.end = 1.0;
        assert_eq!(s.size_hint(), "This part already fits in 1 MiB");
    }

    #[test]
    fn lines_are_cut_at_the_width() {
        let line = vec![span(Look::Title, "abc\x1b[2J"), span(Look::Plain, "\u{4e16}\u{754c}")];
        assert_eq!(styled(&line, 6, false), ("abc?[2".to_string(), 6));
        assert_eq!(styled(&line, 10, false), ("abc?[2J\u{4e16}".to_string(), 9));
    }

    #[test]
    fn what_the_terminal_answers() {
        assert_eq!(parse_graphics("\x1b[?61;4;6;22c", (10, 20)), Some((10, 20)));
        assert_eq!(parse_graphics("\x1b[6;18;9t\x1b[?62;4c", (10, 20)), Some((9, 18)));
        for answer in ["\x1b[?1;0c", "\x1b[?4;6c", "", "\x1b[6;18;9t"] {
            assert_eq!(parse_graphics(answer, (10, 20)), None, "{answer:?}");
        }
    }

    #[test]
    fn shown_size() {
        assert_eq!(display_size(&json!({"width": 640, "height": 360})), (640.0, 360.0));
        assert_eq!(display_size(&json!({"width": 640, "height": 360, "side_data_list": [{"x": 1}, {"rotation": -90}]})), (360.0, 640.0));
        assert_eq!(display_size(&json!({"width": 1440, "height": 1080, "sample_aspect_ratio": "4:3"})), (1920.0, 1080.0));
        assert_eq!(display_size(&json!({})), (16.0, 9.0));
    }

    /// A small sixel reader: {(x, y): (r, g, b) in percent}.
    fn read_sixel(text: &str, w: usize, h: usize) -> HashMap<(usize, usize), Vec<u32>> {
        let body = text.strip_prefix(&format!("\x1bP0;0;0q\"1;1;{w};{h}")).unwrap().strip_suffix("\x1b\\").unwrap();
        let re = regex::Regex::new(r"#([0-9]+)((?:;[0-9]+){4})?|(?:!([0-9]+))?([?-~])|([$\-])").unwrap();
        let (mut colors, mut pixels, mut color, mut x, mut y) = (HashMap::new(), HashMap::new(), 0, 0, 0);
        for m in re.captures_iter(body) {
            if let Some(n) = m.get(1) {
                color = n.as_str().parse::<u32>().unwrap();
                if let Some(rgb) = m.get(2) {
                    colors.insert(color, rgb.as_str().split(';').skip(2).map(|v| v.parse().unwrap()).collect::<Vec<u32>>());
                }
            } else if let Some(movement) = m.get(5) {
                x = 0;
                y += if movement.as_str() == "-" { 6 } else { 0 };
            } else {
                for _ in 0..m.get(3).map_or(1, |c| c.as_str().parse().unwrap()) {
                    for bit in 0..6 {
                        if (m[4].as_bytes()[0] - 63) >> bit & 1 == 1 {
                            pixels.insert((x, y + bit), colors[&color].clone());
                        }
                    }
                    x += 1;
                }
            }
        }
        pixels
    }

    #[test]
    fn sixel_of_a_tiny_frame() {
        for (zoom, w, h) in [(1, 9, 8), (2, 9, 8), (1, 1, 1), (2, 5, 7)] {
            let index: Vec<u8> = (0..h).flat_map(|y| (0..w).map(move |x| ((x * y + x / 5) % 5) as u8)).collect();
            let mut data = index.clone();
            for i in 0..5u32 {
                data.extend([(i * 51) as u8, (255 - i * 51) as u8, (i * 25) as u8, 255]);
            }
            data.resize(w * h + 1024, 0);
            let pixels = read_sixel(&sixel(&Frame { data, w, h, zoom, indexed: true }), w * zoom, h * zoom);
            assert_eq!(pixels.len(), w * h * zoom * zoom);
            let pc = |v: u32| (v as f64 / 2.55).round() as u32;
            for y in 0..h * zoom {
                for x in 0..w * zoom {
                    let i = index[y / zoom * w + x / zoom] as u32;
                    assert_eq!(pixels[&(x, y)], [pc(i * 25), pc(255 - i * 51), pc(i * 51)]);
                }
            }
        }
    }

    #[test]
    fn rough_frames() {
        let mut data: Vec<u8> = (0..16u8).map(|i| i % 3).collect();
        data.extend([0, 0, 0, 255, 1, 1, 1, 255, 200, 0, 0, 255]);
        data.resize(16 + 1024, 0);
        let rough = Frame { data, w: 4, h: 4, zoom: 1, indexed: true }.rough().unwrap();
        assert_eq!((rough.w, rough.h, rough.zoom, rough.data.len()), (2, 2, 2, 4 + 1024));
        assert_eq!(&rough.data[..4], &[0, 2, 2, 0]);        // pixels 0, 2, 8, 10, and color 1 became color 0
        assert!(rough.rough().is_none());
    }

    #[test]
    fn half_block_text() {
        let text = half_blocks(&Frame { data: (0..48).collect(), w: 4, h: 4, zoom: 1, indexed: false }, 3, 5);
        assert_eq!(text.matches('\u{2580}').count(), 8);
        assert!(text.contains("\x1b[3;5H") && text.contains("\x1b[4;5H") && text.contains("38;2;0;1;2;48;2;12;13;14m"));
    }

    #[test]
    fn long_files_are_sampled_from_all_over_first() {
        assert_eq!(&spread_order(8)[..], &[0, 4, 2, 6, 1, 3, 5, 7]);
    }

    #[test]
    fn frames_are_skipped_when_drawing_is_slow() {
        let count = Arc::new(AtomicUsize::new(0));
        let last = Arc::new(Mutex::new(0));
        let (c, l) = (count.clone(), last.clone());
        let painter = Painter::new(move |_, job| {
            std::thread::sleep(Duration::from_millis(100));
            c.fetch_add(1, Ordering::SeqCst);
            *lock(&l) = job.size.0;
        });
        let frame = Arc::new(Frame { data: vec![0; 12], w: 2, h: 2, zoom: 1, indexed: false });
        for n in 1..=20 {
            painter.paint(Some(Painting { frame: frame.clone(), rough: true, place: (1, 1), size: (n, n) }));
            std::thread::sleep(Duration::from_millis(10));
        }
        wait_until(|| *lock(&last) == 20);
        assert!(count.load(Ordering::SeqCst) < 8);
    }

    // ── with real clips ──

    fn wait_until(mut check: impl FnMut() -> bool) {
        let stop = Instant::now() + Duration::from_secs(30);
        while !check() {
            assert!(Instant::now() < stop, "took too long");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn clip() -> (tempfile::TempDir, PathBuf, Info) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        let made = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i", "testsrc2=s=640x360:r=30:d=4",
                   "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"])
            .arg(&path).status().unwrap();
        assert!(made.success());
        let info = media::get_media_info(&path).unwrap();
        (dir, path, info)
    }

    fn gray(input: &[&std::ffi::OsStr], stdin: Option<&[u8]>) -> Vec<u8> {
        let mut child = Command::new("ffmpeg").args(["-v", "error"]).args(input)
            .args(["-vf", "scale=64:36,format=gray", "-f", "rawvideo", "-"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        let data = stdin.unwrap_or_default().to_vec();
        let writer = std::thread::spawn(move || pipe.write_all(&data));
        let out = child.wait_with_output().unwrap().stdout;
        let _ = writer.join();
        out
    }

    #[test]
    fn pictures_of_a_clip() {
        let (_dir, path, info) = clip();
        let v = media::video_stream(&info).unwrap();
        for cell in [None, Some((10, 20))] {
            let mut pictures = Pictures::new(&path, v, 4.0, cell, || {});
            let (cols, rows) = pictures.fit(60, 20);
            let (w, h) = lock(&pictures.source.store).size;
            assert!(w > h && cols <= 60 && rows <= 20);
            pictures.at(30, true);
            let store = &pictures.source.store;
            wait_until(|| {
                let s = lock(store);
                !s.previews.is_empty() && (29..=31).all(|k| s.near.contains_key(&k))
            });
            {
                let s = lock(store);
                for frame in s.previews.iter().map(|p| &p.1).chain(s.near.values()) {
                    assert_eq!((frame.w * frame.zoom, frame.h * frame.zoom), (w, h));
                    assert_eq!(frame.data.len(), if cell.is_some() { frame.w * frame.h + 1024 } else { w * h * 3 });
                }
            }
            for n in [30, 31, 30, 29] {
                let got = pictures.at(n, true).unwrap();
                assert!(Arc::ptr_eq(&got, &lock(store).near[&n]));
            }
            pictures.close();
            assert!(lock(&pictures.source.store).procs.is_empty());
        }
    }

    #[test]
    fn frames_around_the_cursor_are_the_right_ones() {
        let (_dir, path, info) = clip();
        let mut pictures = Pictures::new(&path, media::video_stream(&info).unwrap(), 4.0, None, || {});
        pictures.fit(64, 18);
        pictures.at(60, true);
        let store = &pictures.source.store;
        wait_until(|| (1..119).all(|k| lock(store).near.contains_key(&k)));
        let source = gray(&["-i".as_ref(), path.as_os_str()], None);
        for n in [1, 44, 45, 60, 61, 118] {
            let f = lock(store).near[&n].clone();
            let size = format!("{}x{}", f.w, f.h);
            let words = ["-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &size, "-i", "-"];
            let args = words.map(std::ffi::OsStr::new);
            let one = gray(&args, Some(&f.data));
            let differs = |frame: &[u8]| frame.iter().zip(&one).map(|(a, b)| a.abs_diff(*b) as u64).sum::<u64>();
            let closest = source.chunks(one.len()).enumerate().min_by_key(|(_, f)| differs(f)).unwrap().0;
            assert_eq!(closest as i64, n);
        }
        pictures.at(119, true);                 // the end: it doesn't keep asking for frames after it
        wait_until(|| {
            let s = lock(store);
            s.near.contains_key(&119) && pictures.source.next_job(&s, None).is_none()
        });
        pictures.close();
    }

    #[test]
    fn holding_a_key_never_waits() {
        let (_dir, path, info) = clip();
        let mut pictures = Pictures::new(&path, media::video_stream(&info).unwrap(), 4.0, Some((10, 20)), || {});
        pictures.fit(40, 10);
        let mut slowest = Duration::ZERO;
        for n in (0..100).step_by(25).chain(0..100).chain((1..=100).rev()) {
            let t = Instant::now();
            pictures.at(n, true);
            slowest = slowest.max(t.elapsed());
            std::thread::sleep(Duration::from_millis(5));
        }
        // the ffmpeg runs that were stopped must not have marked frames as missing
        assert!(lock(&pictures.source.store).tried.iter().all(|&k| k >= 119));
        pictures.at(50, true);
        wait_until(|| lock(&pictures.source.store).near.contains_key(&50));
        pictures.close();
        assert!(slowest < Duration::from_millis(500));
    }

    #[test]
    fn playing_repeats_only_the_part() {
        if which("ffplay").is_none() {
            return;
        }
        std::env::set_var("SDL_VIDEODRIVER", "dummy");
        std::env::set_var("SDL_AUDIODRIVER", "dummy");
        let (_dir, path, info) = clip();
        let seen: Arc<Mutex<Vec<Option<f64>>>> = Default::default();
        let theirs = seen.clone();
        let v = media::video_stream(&info);
        let mut player = Player::new(&path, &info, v, Arc::new(move |_, t| lock(&theirs).push(t)));
        player.play(2.0, 3.0);
        wait_until(|| lock(&seen).windows(2).any(|w| matches!(w, [Some(a), Some(b)] if *a > b + 0.5)));
        assert!(player.status().0 && lock(&seen).iter().flatten().all(|t| (2.0..=3.0).contains(t)));
        player.close();
        assert_eq!(lock(&seen).last(), Some(&None));
        assert!(!player.status().0 && !player.status().1);
    }
}
