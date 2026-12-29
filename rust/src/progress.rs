//! The live progress display: one overall bar plus one bar per file being worked on.

use std::collections::{HashSet, VecDeque};
use std::io::IsTerminal;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::common::{fmt_bytes, fmt_secs};
use crate::console::{self, escape};
use crate::prompts::{cut, line_width, paint, rows_taken, span, Line, Style};

pub const YT_TIP: &str = "(YouTube changes often - try updating yt-dlp)";

const BAR: usize = 26;

/// rich's "dots12"
const SPINNER: [&str; 56] = [
    "⢀⠀", "⡀⠀", "⠄⠀", "⢂⠀", "⡂⠀", "⠅⠀", "⢃⠀", "⡃⠀", "⠍⠀", "⢋⠀", "⡋⠀", "⠍⠁", "⢋⠁", "⡋⠁",
    "⠍⠉", "⠋⠉", "⠋⠉", "⠉⠙", "⠉⠙", "⠉⠩", "⠈⢙", "⠈⡙", "⢈⠩", "⡀⢙", "⠄⡙", "⢂⠩", "⡂⢘", "⠅⡘",
    "⢃⠨", "⡃⢐", "⠍⡐", "⢋⠠", "⡋⢀", "⠍⡁", "⢋⠁", "⡋⠁", "⠍⠉", "⠋⠉", "⠋⠉", "⠉⠙", "⠉⠙", "⠉⠩",
    "⠈⢙", "⠈⡙", "⠈⠩", "⠀⢙", "⠀⡙", "⠀⠩", "⠀⢘", "⠀⡘", "⠀⠨", "⠀⢐", "⠀⡐", "⠀⠠", "⠀⢀", "⠀⡀",
];

// ── how one bar looks ──

/// What one line of the display shows.
struct Bar {
    /// plain text in styled pieces
    description: Line,
    /// 0.0 to 1.0
    frac: f64,
    elapsed: Duration,
    /// seconds
    remaining: Option<f64>,
}

/// "0:01:05"
fn clock(secs: u64) -> String {
    format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// One line, never wider than `width - 1` cells. `tick` is the time the spinner goes by.
fn bar_line(bar: &Bar, width: usize, tick: Duration) -> Line {
    let room = width.saturating_sub(1);
    let finished = bar.frac >= 1.0;
    // a narrow window first shortens the bar, then leaves the times out
    let fixed = |len: usize, times: bool| 2 + 1 + 1 + len + 1 + 4 + if times { 16 } else { 0 };
    let (mut len, mut times) = (BAR, true);
    if room < fixed(len, times) + 10 {
        len = room.saturating_sub(fixed(0, times) + 10).clamp(10, BAR);
        times = room >= fixed(len, true) + 10;
    }
    let flex = room.saturating_sub(fixed(len, times));

    let spinner = if finished { "  " } else { SPINNER[(tick.as_millis() / 80) as usize % SPINNER.len()] };
    let mut line = vec![span(Style::Accent, spinner), span(Style::Plain, " ")];
    let description = cut(&bar.description, flex, "…");
    let pad = flex.saturating_sub(line_width(&description));
    line.extend(description);
    line.push(span(Style::Plain, " ".repeat(pad + 1)));

    let halves = (len as f64 * 2.0 * bar.frac.clamp(0.0, 1.0)) as usize;
    let (full, half) = (halves / 2, halves % 2);
    let color = if finished { Style::Good } else { Style::Accent };
    line.push(span(color, "━".repeat(full) + &"╸".repeat(half)));
    let mut rest = len - full - half;
    let mut back = String::new();
    if rest > 0 && half == 0 && full > 0 {
        back.push('╺');
        rest -= 1;
    }
    back.push_str(&"━".repeat(rest));
    line.push(span(Style::Dim, back));

    // rounded like Python's "{:3.0f}"
    line.push(span(Style::Accent, format!(" {:>3.0}%", bar.frac.clamp(0.0, 1.0) * 100.0)));
    if times {
        let remaining = if finished { Some(0.0) } else { bar.remaining };
        let remaining = remaining.map_or_else(|| "-:--:--".into(), |s| clock(s.ceil() as u64));
        line.push(span(Style::Dim, format!(" {} {remaining}", clock(bar.elapsed.as_secs()))));
    }
    cut(&line, room, "")
}

/// How fast a bar moved in the last 30 seconds, for the remaining time.
struct Speed {
    samples: VecDeque<(Instant, f64)>,
}

impl Speed {
    fn new(now: Instant, value: f64) -> Speed {
        Speed { samples: VecDeque::from([(now, value)]) }
    }

    fn add(&mut self, now: Instant, value: f64) {
        // many updates in a row count as one
        if self.samples.len() > 1 && now.duration_since(self.samples[self.samples.len() - 2].0) < Duration::from_millis(100) {
            self.samples.pop_back();
        }
        self.samples.push_back((now, value));
        while self.samples.len() > 2 && now.duration_since(self.samples[0].0) > Duration::from_secs(30) {
            self.samples.pop_front();
        }
    }

    /// Seconds from the last value to `total`.
    fn remaining(&self, total: f64) -> Option<f64> {
        let (first, last) = (self.samples.front()?, self.samples.back()?);
        let time = last.0.duration_since(first.0).as_secs_f64();
        let moved = last.1 - first.1;
        (time > 0.0 && moved > 0.0).then(|| (total - last.1).max(0.0) * time / moved)
    }
}

// ── the state ──

struct LaneState {
    name: String,
    prefix: String,
    stage: String,
    tags: Vec<String>,
    /// what the lane's bar shows
    bar: f64,
    /// what the lane adds to the overall bar
    part: f64,
    started: Instant,
    /// set when the file is finished, the clock stops then
    stopped: Option<Instant>,
    speed: Speed,
}

struct State {
    total: usize,
    done: usize,
    seen: HashSet<String>,
    lanes: Vec<LaneState>,
    started: Instant,
    speed: Speed,
    /// bars are drawn: stdout is a terminal and finish() hasn't been called
    live: bool,
    color: bool,
    /// the widths of the lines on screen
    drawn: Vec<usize>,
}

impl State {
    fn overall(&self) -> f64 {
        (self.done as f64 + self.lanes.iter().map(|l| l.part).sum::<f64>()).min(self.total as f64)
    }

    fn moved(&mut self) {
        let value = self.overall();
        self.speed.add(Instant::now(), value);
    }

    fn bars(&self, now: Instant) -> Vec<Bar> {
        let mut bars = Vec::new();
        if self.total > 1 {
            let frac = self.overall() / self.total as f64;
            bars.push(Bar {
                description: vec![span(Style::Bold, "Overall"), span(Style::Plain, format!("  {}/{} files", self.done, self.total))],
                frac,
                elapsed: now.duration_since(self.started),
                remaining: self.speed.remaining(self.total as f64),
            });
        }
        for lane in &self.lanes {
            let mut description = Line::new();
            if !lane.name.is_empty() {
                description.push(span(Style::Plain, format!("{}{}", lane.prefix, console::render_as(&lane.name, false))));
                description.push(span(Style::Plain, "  "));
                description.push(span(Style::Dim, console::render_as(&lane.stage, false)));
            }
            bars.push(Bar {
                description,
                frac: lane.bar,
                elapsed: lane.stopped.unwrap_or(now).duration_since(lane.started),
                remaining: lane.speed.remaining(1.0),
            });
        }
        bars
    }

    /// The control codes that go back to the first bar line, where the window is `width` wide now.
    fn home(&self, width: usize) -> String {
        match rows_taken(&self.drawn, width) {
            0 => "\r".into(),
            rows => format!("\x1b[{rows}A\r"),
        }
    }

    /// Draw the bars over the old ones, after `above` (lines that stay).
    fn redraw(&mut self, above: &str) {
        if !self.live {
            return;
        }
        let (width, height) = match crossterm::terminal::size() {
            Ok((w, h)) if w > 0 && h > 0 => (w as usize, h as usize),
            _ => (80, 24),
        };
        let now = Instant::now();
        let mut out = self.home(width);
        if !above.is_empty() {
            out.push_str("\x1b[J");
            out.push_str(above);
            out.push('\n');
        }
        self.drawn.clear();
        for bar in self.bars(now).iter().take(height.saturating_sub(1).max(1)) {
            let line = bar_line(bar, width, now.duration_since(self.started));
            self.drawn.push(line_width(&line));
            out.push_str(&paint(&line, self.color));
            out.push_str("\x1b[K\n");
        }
        out.push_str("\x1b[J");
        console::print_raw(&out);
    }

    /// Print a line with tags that stays.
    fn print(&mut self, text: &str) {
        if self.live {
            self.redraw(&console::render(text));
        } else {
            console::print(text);
        }
    }

    fn clear(&mut self) {
        if !self.live {
            return;
        }
        let width = console::width();
        console::print_raw(&format!("{}\x1b[J\x1b[?25h", self.home(width)));
        self.drawn.clear();
        self.live = false;
    }

    fn number(&self, i: usize) -> String {
        if self.total > 1 {
            format!("[dim]{i:>w$}/{}[/]  ", self.total, w = self.total.to_string().len())
        } else {
            String::new()
        }
    }

    /// A file is over: print its line and count it.
    fn advance(&mut self, lane: usize, text: &str) {
        self.lanes[lane].part = 0.0;
        self.lanes[lane].stopped = Some(Instant::now());
        self.done += 1;
        self.moved();
        self.print(text);
    }
}

// ── the display ──

struct Shared {
    state: Mutex<State>,
    stop: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A batch: the overall bar and file counter shared by every lane, plus one lane per worker.
pub struct Ui {
    shared: Arc<Shared>,
    redrawer: Mutex<Option<JoinHandle<()>>>,
}

/// One live bar for whichever file a worker currently has. Only one thread uses it, `&self` everywhere is for convenience.
pub struct Lane {
    ui: Arc<Ui>,
    n: usize,
}

fn terminal_for_bars() -> bool {
    let terminal = std::io::stdout().is_terminal();
    #[cfg(windows)]
    let terminal = terminal && crossterm::ansi_support::supports_ansi();
    terminal
}

impl Ui {
    pub fn new(total: usize, workers: usize) -> Arc<Ui> {
        let now = Instant::now();
        let lanes = (0..workers.max(1))
            .map(|_| LaneState {
                name: String::new(),
                prefix: String::new(),
                stage: String::new(),
                tags: Vec::new(),
                bar: 0.0,
                part: 0.0,
                started: now,
                stopped: None,
                speed: Speed::new(now, 0.0),
            })
            .collect();
        let live = terminal_for_bars();
        let state = State {
            total,
            done: 0,
            seen: HashSet::new(),
            lanes,
            started: now,
            speed: Speed::new(now, 0.0),
            live,
            color: std::env::var_os("NO_COLOR").is_none(),
            drawn: Vec::new(),
        };
        let shared = Arc::new(Shared { state: Mutex::new(state), stop: Condvar::new() });
        let redrawer = live.then(|| {
            console::print_raw("\x1b[?25l");
            // the thread holds only the shared part, so dropping the Ui ends it
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut state = shared.lock();
                while state.live {
                    state.redraw("");
                    state = shared.stop.wait_timeout(state, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
                }
            })
        });
        Arc::new(Ui { shared, redrawer: Mutex::new(redrawer) })
    }

    /// The n-th worker's bar.
    pub fn lane(self: &Arc<Ui>, n: usize) -> Lane {
        let n = n % self.shared.lock().lanes.len();
        Lane { ui: self.clone(), n }
    }

    /// Remove the bars. What was printed stays.
    pub fn finish(&self) {
        self.shared.lock().clear();
        self.shared.stop.notify_all();
        if let Some(thread) = self.redrawer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The line under "failed after": ffmpeg says what went wrong last, yt-dlp says it first (a tip follows).
fn failure_text(reason: &str) -> String {
    let lines: Vec<&str> = reason.trim().lines().collect();
    let shorten = |line: &str| escape(&line.chars().take(200).collect::<String>());
    match (lines.first(), lines.last()) {
        (Some(first), Some(&YT_TIP)) => format!("{}\n      [dim]{}[/]", shorten(first), escape(YT_TIP)),
        (_, Some(last)) => shorten(last),
        _ => "failed".into(),
    }
}

/// At most 46 characters.
fn short_name(name: &str) -> String {
    if name.chars().count() <= 46 {
        name.into()
    } else {
        name.chars().take(43).collect::<String>() + "..."
    }
}

impl Lane {
    fn state(&self) -> MutexGuard<'_, State> {
        self.ui.shared.lock()
    }

    pub fn begin(&self, i: usize, name: &str) {
        {
            let mut state = self.state();
            let total = state.total;
            let lane = &mut state.lanes[self.n];
            lane.name = escape(&short_name(name));
            lane.prefix = if total > 1 { format!("{i}/{total}  ") } else { String::new() };
            lane.tags.clear();
            lane.part = 0.0;
            lane.started = Instant::now();
            lane.stopped = None;
        }
        self.stage("starting");
    }

    /// What is being done to the file now. Sets the bar to 0.
    pub fn stage(&self, text: &str) {
        let mut state = self.state();
        let lane = &mut state.lanes[self.n];
        lane.stage = text.into();
        lane.bar = 0.0;
        lane.speed = Speed::new(Instant::now(), 0.0);
    }

    /// 0.0 to 1.0
    pub fn tick(&self, frac: f64) {
        let frac = if frac.is_nan() { 0.0 } else { frac.clamp(0.0, 1.0) };
        let mut state = self.state();
        let lane = &mut state.lanes[self.n];
        (lane.bar, lane.part) = (frac, frac);
        lane.speed.add(Instant::now(), frac);
        state.moved();
    }

    /// Print a line (with tags) above the bars.
    pub fn note(&self, text: &str) {
        self.state().print(text);
    }

    /// The same, but only the first time in this batch for this key.
    pub fn once(&self, key: &str, text: &str) {
        let mut state = self.state();
        if state.seen.insert(key.into()) {
            state.print(text);
        }
    }

    /// A remark for the "done" line.
    pub fn tag(&self, text: &str) {
        let mut state = self.state();
        let tags = &mut state.lanes[self.n].tags;
        if !text.is_empty() && !tags.iter().any(|t| t == text) {
            tags.push(text.into());
        }
    }

    /// The current file's name, shortened and escaped.
    pub fn name(&self) -> String {
        self.state().lanes[self.n].name.clone()
    }

    pub fn done(&self, i: usize, name: &str, dst: &Path, secs: f64, src_size: Option<u64>) {
        let size = dst.metadata().ok().map(|m| fmt_bytes(m.len()));
        let size = match (size, src_size.filter(|&n| n > 0)) {
            (Some(new), Some(old)) => format!("  [dim]{:>10} →[/] {new:>10}", fmt_bytes(old)),
            (Some(new), None) => format!("  {new:>10}"),
            (None, _) => String::new(),
        };
        let mut state = self.state();
        let tags = &state.lanes[self.n].tags;
        let tags = if tags.is_empty() { String::new() } else { format!("  [dim]({})[/]", tags.join(", ")) };
        let text = format!(
            "[green]✓[/] {}{}  [green]done in {}[/]{size}{tags}",
            state.number(i),
            escape(name),
            fmt_secs(secs)
        );
        state.advance(self.n, &text);
    }

    pub fn skipped(&self, i: usize, name: &str, reason: &str) {
        let mut state = self.state();
        let text = format!("[accent]-[/] {}{}  [accent]skipped[/]  [dim]{}[/]", state.number(i), escape(name), escape(reason));
        state.advance(self.n, &text);
    }

    pub fn fail(&self, i: usize, name: &str, reason: &str, secs: f64) {
        let mut state = self.state();
        let text = format!(
            "[red]✗[/] {}{}  [red]failed after {}[/]\n      {}",
            state.number(i),
            escape(name),
            fmt_secs(secs),
            failure_text(reason)
        );
        state.advance(self.n, &text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(frac: f64) -> Bar {
        Bar {
            description: vec![span(Style::Plain, "1/3  a rather long file name [1].mp4  "), span(Style::Dim, "encoding")],
            frac,
            elapsed: Duration::from_secs(65),
            remaining: Some(3599.2),
        }
    }

    #[test]
    fn bars_are_one_line() {
        for width in [1, 10, 30, 50, 61, 80, 200] {
            for frac in [0.0, 0.01, 0.5, 1.0] {
                assert!(line_width(&bar_line(&bar(frac), width, Duration::ZERO)) <= width.saturating_sub(1), "{width}");
            }
        }
        let line = paint(&bar_line(&bar(0.5), 80, Duration::ZERO), false);
        assert_eq!(line_width(&vec![span(Style::Plain, line.clone())]), 79);
        assert!(line.contains(&format!("… {}╺{}  50% 0:01:05 1:00:00", "━".repeat(13), "━".repeat(12))), "{line}");
        let line = paint(&bar_line(&bar(1.0), 120, Duration::ZERO), false);
        assert!(line.starts_with("   1/3  a rather long file name [1].mp4  encoding "), "{line}");
        assert!(line.ends_with(&format!("{} 100% 0:01:05 0:00:00", "━".repeat(26))), "{line}");
        assert!(paint(&bar_line(&bar(0.5), 120, Duration::ZERO), true).contains("\x1b[38;2;0;215;255m━"));
    }

    #[test]
    fn remaining_time() {
        let start = Instant::now();
        let mut speed = Speed::new(start, 0.0);
        assert_eq!(speed.remaining(1.0), None);
        speed.add(start + Duration::from_secs(10), 0.25);
        assert_eq!(speed.remaining(1.0), Some(30.0));
    }

    #[test]
    fn texts() {
        assert_eq!(failure_text("first\nlast [x]\n"), "last \\[x]");
        assert_eq!(failure_text(&format!("first\n{YT_TIP}")), format!("first\n      [dim]{YT_TIP}[/]"));
        assert_eq!(failure_text("  "), "failed");
        assert_eq!(short_name(&"x".repeat(50)).len(), 46);
    }

    #[test]
    fn lanes_and_counting() {
        let ui = Ui::new(3, 2);
        let (a, b) = (ui.lane(0), ui.lane(1));
        a.begin(1, "[a].mp4");
        a.tick(0.5);
        b.begin(2, "b.mp4");
        b.tick(0.25);
        assert_eq!(a.name(), "\\[a].mp4");
        assert_eq!(ui.shared.lock().overall(), 0.75);
        a.skipped(1, "[a].mp4", "small");
        assert_eq!(ui.shared.lock().overall(), 1.25);
        ui.finish();
        ui.finish();
    }
}
