//! The questions: menus that can go back, text fields and pick lists. Ctrl+C in any of them is Error::Interrupted.
//!
//! Each question is a small state machine (`Widget`): a key changes the state, `view` turns the state into lines. Only
//! `run` and `Screen` touch the terminal.

use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use std::time::Duration;

use crossterm::cursor::{Hide, MoveDown, MoveToColumn, MoveUp, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::Print;
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{execute, queue};
use unicode_width::UnicodeWidthChar;

use crate::console::{self, ACCENT, GOOD};
use crate::types::{Error, Result};

/// A line of a menu and what picking it means.
#[derive(Debug, Clone)]
pub struct Choice<T> {
    pub title: String,
    pub value: T,
}

pub fn choice<T>(title: impl Into<String>, value: T) -> Choice<T> {
    Choice { title: title.into(), value }
}

/// Checks a typed text: Err is the message to show while it isn't right.
pub type Check<'a> = &'a dyn Fn(&str) -> std::result::Result<(), String>;

// ── colored lines (the progress display uses these too) ──

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Style {
    Plain,
    Bold,
    Dim,
    Grey,
    Red,
    Accent,
    AccentBold,
    Good,
}

pub(crate) type Line = Vec<(Style, String)>;

pub(crate) fn span(style: Style, text: impl Into<String>) -> (Style, String) {
    (style, text.into())
}

pub(crate) fn char_width(c: char) -> usize {
    // U+FE0F turns the sign before it into a wide emoji
    if c == '\u{fe0f}' { 1 } else { c.width().unwrap_or(1) }
}

pub(crate) fn text_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

pub(crate) fn line_width(line: &Line) -> usize {
    line.iter().map(|(_, t)| text_width(t)).sum()
}

/// At most `width` cells of the line, ending in `mark` when something was cut off. Control characters become spaces.
pub(crate) fn cut(line: &Line, width: usize, mark: &str) -> Line {
    let fits = line_width(line) <= width;
    let room = if fits { width } else { width.saturating_sub(text_width(mark)) };
    let mut used = 0;
    let mut out = Line::new();
    for (style, text) in line {
        let mut kept = String::new();
        let mut full = false;
        for c in text.chars() {
            let c = if c.is_control() { ' ' } else { c };
            if used + char_width(c) > room {
                full = true;
                break;
            }
            used += char_width(c);
            kept.push(c);
        }
        if full {
            kept.push_str(if width >= text_width(mark) { mark } else { "" });
            out.push((*style, kept));
            break;
        }
        out.push((*style, kept));
    }
    out
}

/// The line with terminal color codes, or as plain text when `color` is false.
pub(crate) fn paint(line: &Line, color: bool) -> String {
    let rgb = |(r, g, b): (u8, u8, u8)| format!("38;2;{r};{g};{b}");
    let mut out = String::new();
    for (style, text) in line {
        let code = match style {
            Style::Plain => String::new(),
            Style::Bold => "1".into(),
            Style::Dim => "2".into(),
            Style::Grey => rgb((128, 128, 128)),
            Style::Red => "31".into(),
            Style::Accent => rgb(ACCENT),
            Style::AccentBold => format!("1;{}", rgb(ACCENT)),
            Style::Good => rgb(GOOD),
        };
        if !color || code.is_empty() || text.is_empty() {
            out.push_str(text);
        } else {
            out.push_str(&format!("\x1b[{code}m{text}\x1b[0m"));
        }
    }
    out
}

/// How many rows lines of these widths take in a window this wide (a terminal rewraps them when it gets narrower).
pub(crate) fn rows_taken(widths: &[usize], width: usize) -> usize {
    widths.iter().map(|w| w.div_ceil(width.max(1)).max(1)).sum()
}

// ── what the questions share ──

/// What to put on the screen: the lines and, for text fields, where the cursor is (row, column).
struct View {
    lines: Vec<Line>,
    cursor: Option<(usize, usize)>,
}

trait Widget {
    type Out;
    /// Some(answer) when the question is answered.
    fn key(&mut self, key: KeyEvent) -> Option<Self::Out>;
    fn paste(&mut self, _text: &str) {}
    /// Whether Enter can be a part of pasted text here.
    fn takes_text(&self) -> bool {
        false
    }
    fn view(&mut self, width: usize, height: usize) -> View;
    fn message(&self) -> &str;
    fn answer(&self, out: &Self::Out) -> String;
}

/// Windows also reports when a key is let go, that one doesn't count.
fn pressed(key: &KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

/// Ctrl held for a shortcut. AltGr arrives as Ctrl+Alt on Windows and types a character.
fn ctrl(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT)
}

fn is_ctrl_c(key: &KeyEvent) -> bool {
    ctrl(key) && matches!(key.code, KeyCode::Char('c' | 'C'))
}

/// "? message hint". A hint that doesn't fit goes on lines of its own.
fn header(message: &str, hint: &str, width: usize) -> Vec<Line> {
    let mut first = vec![span(Style::AccentBold, "? "), span(Style::Bold, message)];
    let room = width.saturating_sub(1);
    if hint.is_empty() {
        return vec![first];
    }
    if line_width(&first) + 1 + text_width(hint) <= room {
        first.push(span(Style::Grey, format!(" {hint}")));
        return vec![first];
    }
    let mut lines = vec![first];
    let mut row = String::new();
    for word in hint.split(' ') {
        if !row.is_empty() && 2 + text_width(&row) + 1 + text_width(word) > room {
            lines.push(vec![span(Style::Grey, format!("  {row}"))]);
            row.clear();
        }
        if !row.is_empty() {
            row.push(' ');
        }
        row.push_str(word);
    }
    lines.push(vec![span(Style::Grey, format!("  {row}"))]);
    lines
}

/// The first line to show so that line `at` of `len` is inside a window of `window` lines that started at `top`.
fn scroll_to(top: usize, at: usize, len: usize, window: usize) -> usize {
    let top = top.min(len.saturating_sub(window));
    if at < top {
        at
    } else if at >= top + window {
        at + 1 - window
    } else {
        top
    }
}

/// Move a pointer in a list of `len` lines. False if the key isn't one for moving.
fn steer(at: &mut usize, len: usize, key: &KeyEvent) -> bool {
    if ctrl(key) {
        return false;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => *at = (*at + len - 1) % len,
        KeyCode::Down | KeyCode::Char('j') => *at = (*at + 1) % len,
        KeyCode::Home => *at = 0,
        KeyCode::End => *at = len - 1,
        _ => return false,
    }
    true
}

// ── menus ──

struct Menu {
    message: String,
    titles: Vec<String>,
    at: usize,
    top: usize,
}

impl Widget for Menu {
    type Out = usize;

    fn key(&mut self, key: KeyEvent) -> Option<usize> {
        if !steer(&mut self.at, self.titles.len(), &key) && key.code == KeyCode::Enter {
            return Some(self.at);
        }
        None
    }

    fn view(&mut self, width: usize, height: usize) -> View {
        let mut lines = header(&self.message, "(Use arrow keys)", width);
        let window = height.saturating_sub(lines.len() + 1).max(1);
        self.top = scroll_to(self.top, self.at, self.titles.len(), window);
        for (i, title) in self.titles.iter().enumerate().skip(self.top).take(window) {
            lines.push(if i == self.at {
                vec![span(Style::AccentBold, format!(" > {title}"))]
            } else {
                vec![span(Style::Plain, format!("   {title}"))]
            });
        }
        View { lines, cursor: None }
    }

    fn message(&self) -> &str {
        &self.message
    }

    fn answer(&self, out: &usize) -> String {
        self.titles[*out].clone()
    }
}

/// The checkbox list.
struct Checks {
    message: String,
    labels: Vec<String>,
    ticked: Vec<bool>,
    at: usize,
    top: usize,
    /// where a Shift selection starts: the last Space, or the pointer if Space wasn't used
    anchor: Option<usize>,
}

impl Checks {
    fn new(message: &str, labels: &[String]) -> Checks {
        Checks { message: message.into(), labels: labels.to_vec(), ticked: vec![false; labels.len()], at: 0, top: 0, anchor: None }
    }

    /// Stops at the ends, wrapping around would select the whole list.
    fn extend(&mut self, down: bool) {
        let anchor = *self.anchor.get_or_insert(self.at);
        if down && self.at + 1 < self.labels.len() {
            self.at += 1;
        } else if !down && self.at > 0 {
            self.at -= 1;
        }
        self.ticked[anchor.min(self.at)..=anchor.max(self.at)].fill(true);
    }
}

impl Widget for Checks {
    /// None is Esc: back.
    type Out = Option<Vec<usize>>;

    fn key(&mut self, key: KeyEvent) -> Option<Self::Out> {
        let chosen = |ticked: &[bool]| (0..ticked.len()).filter(|&i| ticked[i]).collect::<Vec<_>>();
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Up if shift => self.extend(false),
            KeyCode::Down if shift => self.extend(true),
            KeyCode::Esc => return Some(None),
            KeyCode::Enter => return Some(Some(chosen(&self.ticked))),
            _ if ctrl(&key) => {}
            KeyCode::Char(' ') => {
                self.ticked[self.at] = !self.ticked[self.at];
                self.anchor = Some(self.at);
            }
            KeyCode::Char('a') => {
                let all = self.ticked.iter().all(|&t| t);
                self.ticked.fill(!all);
            }
            KeyCode::Char('i') => self.ticked.iter_mut().for_each(|t| *t = !*t),
            _ => {
                steer(&mut self.at, self.labels.len(), &key);
            }
        }
        None
    }

    fn view(&mut self, width: usize, height: usize) -> View {
        let hint = "(Space selects, Shift+Up/Down extends the selection, a = all, i = invert, Enter = confirm, Esc = back)";
        let mut lines = header(&self.message, hint, width);
        let window = height.saturating_sub(lines.len() + 1).max(1);
        self.top = scroll_to(self.top, self.at, self.labels.len(), window);
        for (i, label) in self.labels.iter().enumerate().skip(self.top).take(window) {
            let (here, ticked) = (i == self.at, self.ticked[i]);
            let mark = if ticked { span(Style::Good, "● ") } else { span(Style::Plain, "○ ") };
            let style = match (here, ticked) {
                (true, _) => Style::AccentBold,
                (false, true) => Style::Good,
                (false, false) => Style::Plain,
            };
            let pointer = if here { span(Style::AccentBold, " > ") } else { span(Style::Plain, "   ") };
            lines.push(vec![pointer, mark, span(style, label.as_str())]);
        }
        View { lines, cursor: None }
    }

    fn message(&self) -> &str {
        &self.message
    }

    fn answer(&self, out: &Self::Out) -> String {
        let n = out.as_ref().map_or_else(|| self.ticked.iter().filter(|&&t| t).count(), Vec::len);
        format!("done ({n} selected)")
    }
}

// ── yes or no ──

struct Confirm {
    message: String,
    default: bool,
}

impl Widget for Confirm {
    type Out = bool;

    fn key(&mut self, key: KeyEvent) -> Option<bool> {
        match key.code {
            KeyCode::Enter => Some(self.default),
            _ if ctrl(&key) => None,
            KeyCode::Char('y' | 'Y') => Some(true),
            KeyCode::Char('n' | 'N') => Some(false),
            _ => None,
        }
    }

    fn view(&mut self, width: usize, _height: usize) -> View {
        let lines = header(&self.message, if self.default { "(Y/n)" } else { "(y/N)" }, width);
        let row = lines.len() - 1;
        let col = (line_width(&lines[row]) + 1).min(width.saturating_sub(1));
        View { lines, cursor: Some((row, col)) }
    }

    fn message(&self) -> &str {
        &self.message
    }

    fn answer(&self, out: &bool) -> String {
        if *out { "Yes" } else { "No" }.into()
    }
}

// ── text ──

/// The list shown after Tab.
struct Completion {
    names: Vec<String>,
    at: usize,
    top: usize,
    /// the text and cursor from before the first Tab, for Esc
    before: (Vec<char>, usize),
}

struct Field<'a> {
    message: String,
    hint: String,
    text: Vec<char>,
    cursor: usize,
    /// the first character shown
    scroll: usize,
    check: Option<Check<'a>>,
    error: Option<String>,
    paths: bool,
    completion: Option<Completion>,
}

/// The names that can continue what is typed: (where in the text the name starts, the names, folders end in a separator).
fn complete(typed: &str) -> (usize, Vec<String>) {
    let quote = usize::from(typed.starts_with(['"', '\'']));
    let rest = &typed[quote..];
    let cut = rest.rfind(|c| c == '/' || (cfg!(windows) && c == '\\')).map_or(0, |i| i + 1);
    let (folder, part) = rest.split_at(cut);
    let dir = if folder.is_empty() { std::path::PathBuf::from(".") } else { crate::common::to_path(folder) };
    let separator = if folder.contains('/') || !cfg!(windows) { '/' } else { '\\' };
    let fold = |s: &str| if cfg!(windows) { s.to_lowercase() } else { s.to_string() };
    let want = fold(part);
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let mut name = entry.file_name().into_string().ok()?;
            if !fold(&name).starts_with(&want) || (name.starts_with('.') && !part.starts_with('.')) {
                return None;
            }
            if entry.path().is_dir() {
                name.push(separator);
            }
            Some(name)
        })
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    (typed[..quote + cut].chars().count(), names)
}

impl<'a> Field<'a> {
    fn new(message: &str, hint: &str, default: &str, check: Option<Check<'a>>, paths: bool) -> Field<'a> {
        let text: Vec<char> = default.chars().collect();
        let cursor = text.len();
        Field { message: message.into(), hint: hint.into(), text, cursor, scroll: 0, check, error: None, paths, completion: None }
    }

    fn typed(&self) -> String {
        self.text.iter().collect()
    }

    fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += 1;
    }

    /// Put a name from the list in place of what was typed of the name.
    fn fill(&mut self, start: usize, name: &str) {
        self.text.truncate(start);
        self.text.extend(name.chars());
        self.cursor = self.text.len();
    }

    fn tab(&mut self, backwards: bool) {
        if let Some(mut c) = self.completion.take() {
            let n = c.names.len();
            c.at = (c.at + if backwards { n - 1 } else { 1 }) % n;
            let start = complete_start(&c.before.0[..c.before.1]);
            let tail = c.before.0[c.before.1..].to_vec();
            self.fill(start, &c.names[c.at]);
            self.text.extend(tail);
            self.completion = Some(c);
            return;
        }
        let head: String = self.text[..self.cursor].iter().collect();
        let (start, names) = complete(&head);
        let Some(first) = names.get(if backwards { names.len().saturating_sub(1) } else { 0 }).cloned() else { return };
        let before = (self.text.clone(), self.cursor);
        let tail = self.text[self.cursor..].to_vec();
        self.fill(start, &first);
        self.text.extend(tail);
        if names.len() > 1 {
            let at = if backwards { names.len() - 1 } else { 0 };
            self.completion = Some(Completion { names, at, top: 0, before });
        }
    }
}

/// Where the name being completed starts in the text before the cursor.
fn complete_start(head: &[char]) -> usize {
    let quote = usize::from(matches!(head.first(), Some('"' | '\'')));
    head.iter().rposition(|&c| c == '/' || (cfg!(windows) && c == '\\')).map_or(quote, |i| i + 1)
}

impl Widget for Field<'_> {
    type Out = String;

    fn key(&mut self, key: KeyEvent) -> Option<String> {
        self.error = None;
        match key.code {
            KeyCode::Tab if self.paths => {
                self.tab(false);
                return None;
            }
            KeyCode::BackTab if self.paths => {
                self.tab(true);
                return None;
            }
            _ => {}
        }
        // any other key keeps what the list has put in; Enter and Esc only close the list
        if let Some(c) = self.completion.take() {
            match key.code {
                KeyCode::Enter => return None,
                KeyCode::Esc => {
                    (self.text, self.cursor) = c.before;
                    return None;
                }
                _ => {}
            }
        }
        let len = self.text.len();
        match key.code {
            KeyCode::Enter => {
                let typed = self.typed();
                match self.check.map_or(Ok(()), |check| check(&typed)) {
                    Ok(()) => return Some(typed),
                    Err(message) => self.error = Some(message),
                }
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(len),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = len,
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.text.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < len => {
                self.text.remove(self.cursor);
            }
            KeyCode::Char('a') if ctrl(&key) => self.cursor = 0,
            KeyCode::Char('e') if ctrl(&key) => self.cursor = len,
            KeyCode::Char('u') if ctrl(&key) => {
                self.text.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char(c) if !ctrl(&key) && !c.is_control() => self.insert(c),
            _ => {}
        }
        None
    }

    /// Pasted text stays one line.
    fn paste(&mut self, text: &str) {
        self.error = None;
        self.completion = None;
        let text = text.trim_matches(['\r', '\n']).replace("\r\n", " ");
        for c in text.chars() {
            self.insert(if c.is_control() { ' ' } else { c });
        }
    }

    fn takes_text(&self) -> bool {
        self.completion.is_none()
    }

    fn view(&mut self, width: usize, height: usize) -> View {
        let room = width.saturating_sub(1);
        let mut lines = header(&self.message, &self.hint, width);
        // the field follows the question, or gets its own line when there is little space left
        let own_line = lines.len() > 1 || room.saturating_sub(line_width(&lines[0]) + 1) < 20;
        let mut field = if own_line { Line::new() } else { lines.pop().unwrap_or_default() };
        field.push(span(Style::Plain, if own_line { "  " } else { " " }));
        let before = line_width(&field);
        let avail = room.saturating_sub(before).max(2);

        let span_width = |chars: &[char]| chars.iter().map(|&c| char_width(c)).sum::<usize>();
        self.scroll = self.scroll.min(self.cursor);
        while self.scroll < self.cursor && span_width(&self.text[self.scroll..self.cursor]) >= avail {
            self.scroll += 1;
        }
        while self.scroll > 0 && span_width(&self.text[self.scroll - 1..]) < avail {
            self.scroll -= 1;
        }
        let shown: String = self.text[self.scroll..].iter().collect();
        field.extend(cut(&vec![span(Style::Plain, shown)], avail, ""));
        let cursor = (lines.len(), (before + span_width(&self.text[self.scroll..self.cursor])).min(room));
        lines.push(field);

        if let Some(error) = &self.error {
            lines.push(vec![span(Style::Red, error.as_str())]);
        }
        if let Some(c) = &mut self.completion {
            let window = height.saturating_sub(lines.len() + 1).clamp(1, 8);
            c.top = scroll_to(c.top, c.at, c.names.len(), window);
            for (i, name) in c.names.iter().enumerate().skip(c.top).take(window) {
                lines.push(if i == c.at {
                    vec![span(Style::AccentBold, format!(" > {name}"))]
                } else {
                    vec![span(Style::Plain, format!("   {name}"))]
                });
            }
        }
        View { lines, cursor: Some(cursor) }
    }

    fn message(&self) -> &str {
        &self.message
    }

    fn answer(&self, out: &String) -> String {
        out.clone()
    }
}

// ── the terminal ──

/// Events that were read ahead to tell pasted text from typing.
static AHEAD: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

fn ahead() -> std::sync::MutexGuard<'static, VecDeque<Event>> {
    AHEAD.lock().unwrap_or_else(|e| e.into_inner())
}

fn next_event() -> Result<Event> {
    if let Some(event) = ahead().pop_front() {
        return Ok(event);
    }
    Ok(event::read()?)
}

fn more_waiting() -> Result<bool> {
    Ok(!ahead().is_empty() || event::poll(Duration::ZERO)?)
}

/// Windows has no bracketed paste, the text comes as fast typing: an Enter with more characters right behind it is
/// a line break inside the pasted text.
fn inside_paste() -> Result<bool> {
    while event::poll(Duration::from_millis(10))? {
        let event = event::read()?;
        let mut queue = ahead();
        queue.push_back(event);
        if queue.len() > 64 {
            break;
        }
    }
    Ok(ahead().iter().any(|e| matches!(e, Event::Key(k) if pressed(k) && matches!(k.code, KeyCode::Char(_)))))
}

/// Raw mode, and the lines of the question being asked. Dropping it puts the terminal back.
struct Screen {
    color: bool,
    /// the widths of the lines on screen
    widths: Vec<usize>,
    /// the line and column the cursor was left at
    cursor: (usize, usize),
}

impl Screen {
    fn new() -> Result<Screen> {
        #[cfg(windows)]
        let ansi = crossterm::ansi_support::supports_ansi();
        #[cfg(not(windows))]
        let ansi = true;
        terminal::enable_raw_mode()?;
        let screen = Screen { color: ansi && std::env::var_os("NO_COLOR").is_none(), widths: Vec::new(), cursor: (0, 0) };
        #[cfg(not(windows))]
        execute!(std::io::stdout(), event::EnableBracketedPaste)?;
        Ok(screen)
    }

    fn draw(&mut self, view: View, width: usize, height: usize) -> Result<()> {
        let mut out = std::io::stdout().lock();
        // where the first line is now, also after the window got narrower and the terminal rewrapped
        let up = rows_taken(&self.widths[..self.cursor.0.min(self.widths.len())], width) + self.cursor.1 / width.max(1);
        queue!(out, Hide, MoveToColumn(0))?;
        if up > 0 {
            queue!(out, MoveUp(up as u16))?;
        }
        queue!(out, Clear(ClearType::FromCursorDown))?;
        // never taller than the window, lines scrolled away can't be redrawn
        let lines: Vec<Line> = view.lines.iter().take(height.max(1)).map(|l| cut(l, width.saturating_sub(1), "…")).collect();
        self.widths = lines.iter().map(line_width).collect();
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                queue!(out, Print("\r\n"))?;
            }
            queue!(out, Print(paint(line, self.color)))?;
        }
        let last = lines.len().saturating_sub(1);
        let (row, col) = match view.cursor {
            Some((row, col)) => (row.min(last), col),
            None => (last, self.widths.last().copied().unwrap_or(0)),
        };
        if last > row {
            queue!(out, MoveUp((last - row) as u16))?;
        }
        queue!(out, MoveToColumn(col as u16))?;
        if view.cursor.is_some() {
            queue!(out, Show)?;
        }
        self.cursor = (row, col);
        out.flush()?;
        Ok(())
    }

    /// Leave what is on screen and continue below it.
    fn leave(&mut self) {
        if self.widths.is_empty() {
            return;
        }
        let mut out = std::io::stdout().lock();
        let down = self.widths.len() - 1 - self.cursor.0.min(self.widths.len() - 1);
        if down > 0 {
            let _ = queue!(out, MoveDown(down as u16));
        }
        let _ = queue!(out, Print("\r\n"));
        let _ = out.flush();
        self.widths.clear();
        self.cursor = (0, 0);
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.leave();
        let mut out = std::io::stdout();
        #[cfg(not(windows))]
        let _ = execute!(out, event::DisableBracketedPaste);
        let _ = execute!(out, Show);
        let _ = terminal::disable_raw_mode();
    }
}

fn window_size() -> (usize, usize) {
    match terminal::size() {
        Ok((w, h)) if w > 0 && h > 0 => (w as usize, h as usize),
        _ => (80, 24),
    }
}

/// Ask one question and leave "? message answer" behind.
fn run<W: Widget>(mut widget: W) -> Result<W::Out> {
    if !std::io::stdin().is_terminal() {
        return Err(Error::Other("There is no terminal to ask in".into()));
    }
    let mut screen = Screen::new()?;
    let out = 'asking: loop {
        // several keys at once (a paste) are drawn once
        if !more_waiting()? {
            let (width, height) = window_size();
            screen.draw(widget.view(width, height), width, height)?;
        }
        match next_event()? {
            Event::Key(key) if pressed(&key) => {
                if is_ctrl_c(&key) {
                    return Err(Error::Interrupted);
                }
                if cfg!(windows) && key.code == KeyCode::Enter && widget.takes_text() && inside_paste()? {
                    widget.paste(" ");
                } else if let Some(out) = widget.key(key) {
                    break 'asking out;
                }
            }
            Event::Paste(text) => widget.paste(&text),
            _ => {}
        }
    };
    let (width, height) = window_size();
    let line = vec![
        span(Style::AccentBold, "? "),
        span(Style::Bold, widget.message()),
        span(Style::Plain, " "),
        span(Style::AccentBold, widget.answer(&out)),
    ];
    screen.draw(View { lines: vec![line], cursor: None }, width, height)?;
    Ok(out)
}

// ── the questions ──

/// A menu. The pointer starts on `default` if that is one of the choices.
pub fn select<T: Clone + PartialEq>(message: &str, choices: Vec<Choice<T>>, default: Option<&T>) -> Result<T> {
    if choices.is_empty() {
        return Err(Error::Other(format!("Nothing to choose from: {message}")));
    }
    let at = default.and_then(|d| choices.iter().position(|c| c.value == *d)).unwrap_or(0);
    let titles = choices.iter().map(|c| c.title.clone()).collect();
    let picked = run(Menu { message: message.into(), titles, at, top: 0 })?;
    Ok(choices[picked].value.clone())
}

/// `select` with "<< Back" added when `back_ok`. None means back.
pub fn select_back<T: Clone + PartialEq>(message: &str, choices: Vec<Choice<T>>, back_ok: bool, default: Option<&T>) -> Result<Option<T>> {
    let mut all: Vec<Choice<Option<T>>> = choices.into_iter().map(|c| choice(c.title, Some(c.value))).collect();
    if back_ok {
        all.push(choice("<< Back", None));
    }
    let default = default.map(|d| Some(d.clone()));
    select(message, all, default.as_ref())
}

/// A line of text, starting with `default` filled in.
pub fn text(message: &str, default: &str, check: Option<Check>) -> Result<String> {
    run(Field::new(message, "", default, check, false))
}

fn is_back(text: &str) -> bool {
    matches!(text.trim().to_lowercase().as_str(), "b" | "back")
}

fn back_hint(default: &str, checked: bool) -> String {
    if !default.is_empty() && !checked {
        format!("[Enter for {default}, b to go back]")
    } else {
        "[b to go back]".into()
    }
}

/// What a typed answer of `text_back` means.
fn back_answer(typed: String, default: &str) -> Option<String> {
    if is_back(&typed) {
        None
    } else if typed.trim().is_empty() {
        Some(default.to_string())
    } else {
        Some(typed)
    }
}

/// Text where typing b or back returns None. The field starts empty; Enter with nothing typed gives `default`.
pub fn text_back(message: &str, default: &str, check: Option<Check>) -> Result<Option<String>> {
    let passing = |t: &str| match check {
        Some(check) if !is_back(t) => check(t),
        _ => Ok(()),
    };
    let typed = run(Field::new(message, &back_hint(default, check.is_some()), "", Some(&passing), false))?;
    Ok(back_answer(typed, default))
}

pub fn confirm(message: &str, default: bool) -> Result<bool> {
    run(Confirm { message: message.into(), default })
}

/// Text with completion of file and folder names on Tab.
pub fn path(message: &str) -> Result<String> {
    run(Field::new(message, "", "", None, true))
}

/// For bulk jobs: everything or specific items. The chosen indexes in order.
pub fn choose_items(labels: &[String], noun: &str) -> Result<Vec<usize>> {
    let n = labels.len();
    if n < 2 {
        return Ok((0..n).collect());
    }
    loop {
        let all = select(
            &format!("Process all {n} {noun}, or choose specific ones?"),
            vec![choice(format!("All {n} {noun}"), true), choice("Choose specific ones", false)],
            None,
        )?;
        if all {
            return Ok((0..n).collect());
        }
        loop {
            match run(Checks::new("Pick which ones", labels))? {
                None => break, // back to "all or pick"
                Some(picked) if !picked.is_empty() => return Ok(picked),
                Some(_) => console::print("[yellow]Nothing selected, pick at least one[/yellow]"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn shift(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::SHIFT)
    }

    fn plain(view: &View) -> Vec<String> {
        view.lines.iter().map(|l| paint(l, false)).collect()
    }

    fn menu(n: usize) -> Menu {
        Menu { message: "Pick".into(), titles: (0..n).map(|i| format!("item {i}")).collect(), at: 0, top: 0 }
    }

    fn type_in(field: &mut Field, text: &str) {
        for c in text.chars() {
            field.key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn menus_wrap_around() {
        let mut m = menu(3);
        assert_eq!(m.key(key(KeyCode::Up)), None);
        assert_eq!(m.at, 2);
        m.key(key(KeyCode::Char('j')));
        assert_eq!(m.at, 0);
        m.key(key(KeyCode::End));
        assert_eq!(m.at, 2);
        m.key(key(KeyCode::Char('k')));
        assert_eq!(m.key(key(KeyCode::Enter)), Some(1));
        assert_eq!(plain(&m.view(80, 24)), ["? Pick (Use arrow keys)", "   item 0", " > item 1", "   item 2"]);
    }

    #[test]
    fn long_lists_scroll() {
        let mut m = menu(30);
        assert_eq!(m.view(80, 10).lines.len(), 9);
        m.key(key(KeyCode::Up));
        let shown = plain(&m.view(80, 10));
        assert_eq!((shown[1].as_str(), shown[8].as_str()), ("   item 22", " > item 29"));
        m.key(key(KeyCode::Down));
        assert_eq!(plain(&m.view(80, 10))[1], " > item 0");
    }

    #[test]
    fn lines_are_cut_to_the_window() {
        let line = vec![span(Style::Bold, "ab"), span(Style::Plain, "日本語\tx")];
        assert_eq!(paint(&cut(&line, 20, "…"), false), "ab日本語 x");
        assert_eq!(paint(&cut(&line, 6, "…"), false), "ab日…");
        assert_eq!(paint(&cut(&line, 6, ""), false), "ab日本");
        assert_eq!(rows_taken(&[0, 40, 41], 40), 4);
        for l in Checks::new("Pick which ones", &["a".into()]).view(40, 24).lines {
            assert!(line_width(&l) < 40);
        }
    }

    #[test]
    fn pick_list() {
        let labels: Vec<String> = (0..5).map(|i| i.to_string()).collect();
        let mut c = Checks::new("Pick", &labels);
        c.key(key(KeyCode::Down));
        c.key(key(KeyCode::Char(' ')));
        c.key(shift(KeyCode::Down));
        c.key(shift(KeyCode::Down));
        assert_eq!(c.key(key(KeyCode::Enter)), Some(Some(vec![1, 2, 3])));
        c.key(key(KeyCode::Char('i')));
        assert_eq!(c.key(key(KeyCode::Enter)), Some(Some(vec![0, 4])));
        c.key(key(KeyCode::Char('a')));
        assert_eq!(c.key(key(KeyCode::Enter)).flatten().map(|v| v.len()), Some(5));
        c.key(key(KeyCode::Char('a')));
        c.key(key(KeyCode::End));
        c.key(shift(KeyCode::Down)); // stays at the end, anchor is still the last Space
        assert_eq!(c.at, 4);
        assert_eq!(c.key(key(KeyCode::Enter)), Some(Some(vec![1, 2, 3, 4])));
        assert_eq!(c.key(key(KeyCode::Esc)), Some(None));
        let shown = plain(&c.view(120, 24));
        assert_eq!((shown[1].as_str(), shown.last().map(String::as_str)), ("   ○ 0", Some(" > ● 4")));
    }

    #[test]
    fn editing_and_checking() {
        let check = |t: &str| if t.len() > 2 { Ok(()) } else { Err("Too short".to_string()) };
        let mut f = Field::new("Name", "", "ac", Some(&check), false);
        assert_eq!(f.key(key(KeyCode::Enter)), None);
        assert_eq!(plain(&f.view(80, 24)), ["? Name ac", "Too short"]);
        f.key(key(KeyCode::Left));
        assert!(f.error.is_none());
        type_in(&mut f, "b");
        f.key(key(KeyCode::Home));
        f.key(key(KeyCode::Delete));
        f.key(key(KeyCode::End));
        f.key(key(KeyCode::Backspace));
        type_in(&mut f, "cd");
        assert_eq!(f.key(key(KeyCode::Enter)).as_deref(), Some("bcd"));
        // AltGr types a character
        f.key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL | KeyModifiers::ALT));
        assert_eq!(f.typed(), "bcd@");
    }

    #[test]
    fn pasted_text_is_one_line() {
        let mut f = Field::new("Files", "", "", None, true);
        f.paste("\"C:\\a b.mp4\"\r\n\"C:\\c.mp4\"\n");
        assert_eq!(f.typed(), "\"C:\\a b.mp4\" \"C:\\c.mp4\"");
    }

    #[test]
    fn long_text_scrolls() {
        let mut f = Field::new("Video, photo, audio, folder or YouTube link", "", "", None, true);
        type_in(&mut f, &"abcdefghij".repeat(10));
        let view = f.view(60, 24);
        assert!(view.lines.iter().all(|l| line_width(l) < 60));
        assert!(plain(&view).last().is_some_and(|l| l.ends_with("hij")));
        assert!(view.cursor.is_some_and(|(_, col)| col < 60));
        f.key(key(KeyCode::Home));
        let view = f.view(60, 24);
        assert!(plain(&view).last().is_some_and(|l| l.trim_start().starts_with("abc")));
    }

    #[test]
    fn back() {
        assert_eq!(back_answer(" Back ".into(), "5"), None);
        assert_eq!(back_answer("  ".into(), "5"), Some("5".into()));
        assert_eq!(back_answer("7".into(), "5"), Some("7".into()));
        assert_eq!(back_hint("5", false), "[Enter for 5, b to go back]");
        assert_eq!(back_hint("5", true), "[b to go back]");
    }

    #[test]
    fn tab_completes_names() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["clip1.mp4", "clip2.mp4", ".hidden"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        std::fs::create_dir(dir.path().join("cuts")).unwrap();
        let root = format!("{}/", dir.path().display());
        let mut f = Field::new("Path", "", &format!("\"{root}c"), None, true);
        f.key(key(KeyCode::Tab));
        assert_eq!(f.typed(), format!("\"{root}clip1.mp4"));
        f.key(key(KeyCode::Tab));
        assert_eq!(f.typed(), format!("\"{root}clip2.mp4"));
        f.key(key(KeyCode::Tab));
        assert!(f.typed().starts_with(&format!("\"{root}cuts")));
        assert_eq!(f.view(200, 24).lines.len(), 4);
        f.key(key(KeyCode::Esc));
        assert_eq!(f.typed(), format!("\"{root}c"));
        f.key(key(KeyCode::Tab));
        assert_eq!(f.key(key(KeyCode::Enter)), None); // only closes the list
        assert!(f.completion.is_none());
        assert_eq!(complete(&format!("{root}.")).1, [".hidden"]);
    }
}
