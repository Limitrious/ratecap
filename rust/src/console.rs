//! Printing in color. Text can hold tags like `[bold red]...[/]`, a small part of what Python's rich understands.
//!
//! Known words: bold, dim, red, green, yellow, white, accent, good (combine them with spaces). `[/]` or `[/red]` ends the
//! last one opened. Anything else in brackets is printed as it is. Use `escape` on file names and other foreign text.

use std::io::{IsTerminal, Write};
use std::sync::{Mutex, OnceLock};

/// The same two colors in the menus and in everything printed (red, green, blue).
pub const ACCENT: (u8, u8, u8) = (0x00, 0xd7, 0xff);
pub const GOOD: (u8, u8, u8) = (0x5f, 0xd7, 0x5f);

fn color_works() -> bool {
    static WORKS: OnceLock<bool> = OnceLock::new();
    *WORKS.get_or_init(|| {
        let wanted = std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal();
        #[cfg(windows)]
        let wanted = wanted && crossterm::ansi_support::supports_ansi();
        wanted
    })
}

fn code(style: &str) -> Option<String> {
    let mut codes = Vec::new();
    for word in style.split([' ', '.']) {
        codes.push(match word {
            "bold" => "1".to_string(),
            "dim" => "2".to_string(),
            "red" => "31".to_string(),
            "green" => "32".to_string(),
            "yellow" => "33".to_string(),
            "white" => "37".to_string(),
            "accent" => format!("38;2;{};{};{}", ACCENT.0, ACCENT.1, ACCENT.2),
            "good" => format!("38;2;{};{};{}", GOOD.0, GOOD.1, GOOD.2),
            _ => return None,
        });
    }
    Some(format!("\x1b[{}m", codes.join(";")))
}

/// Make foreign text safe to print between tags.
pub fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('[', "\\[")
}

/// Turn tags into terminal color codes, or leave them out when `color` is false.
pub fn render_as(text: &str, color: bool) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let mut open: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(['\\', '[']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(escaped) = tail.strip_prefix('\\') {
            match escaped.chars().next() {
                Some(c @ ('\\' | '[')) => {
                    out.push(c);
                    rest = &escaped[1..];
                }
                _ => {
                    out.push('\\');
                    rest = escaped;
                }
            }
            continue;
        }
        let tag = tail.find(']').map(|end| (&tail[1..end], &tail[end + 1..]));
        match tag {
            Some((name, after)) if name.starts_with('/') && !open.is_empty() => {
                open.pop();
                if color {
                    out.push_str("\x1b[0m");
                    open.iter().for_each(|c| out.push_str(c));
                }
                rest = after;
            }
            Some((name, after)) if code(name).is_some() => {
                let c = code(name).unwrap_or_default();
                if color {
                    out.push_str(&c);
                }
                open.push(c);
                rest = after;
            }
            _ => {
                out.push('[');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    if color && !open.is_empty() {
        out.push_str("\x1b[0m");
    }
    out
}

pub fn render(text: &str) -> String {
    render_as(text, color_works())
}

/// Print a line with tags. While a progress display is running, use its own functions instead (Lane::note).
pub fn print(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", render(text));
    let _ = out.flush();
}

pub fn width() -> usize {
    crossterm::terminal::size().map(|(w, _)| w as usize).ok().filter(|w| *w > 0).unwrap_or(80)
}

/// A heading with a line after it.
pub fn section(title: &str) {
    let line = "\u{2500}".repeat(width().min(200).saturating_sub(title.chars().count() + 2));
    print(&format!("\n[accent.bold]{title}[/] [accent.dim]{line}[/]"));
}

/// "  Label        value". The value can hold tags.
pub fn kv(label: &str, value: &str) {
    print(&format!("  [dim]{label:<12}[/] {value}"));
}

/// Show a spinning line with `text` while `work` runs. The line is gone afterwards.
pub fn status<T>(text: &str, work: impl FnOnce() -> T) -> T {
    if !color_works() {
        return work();
    }
    let done = std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let (theirs, line) = (done.clone(), render(&format!("[accent.bold]{text}[/]")));
    let spinner = std::thread::spawn(move || {
        const DOTS: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let mut stop = theirs.0.lock().unwrap();
        for dot in DOTS.iter().cycle() {
            print_raw(&format!("\r{} {line}\x1b[K", render(&format!("[accent]{dot}[/]"))));
            stop = theirs.1.wait_timeout(stop, std::time::Duration::from_millis(80)).unwrap().0;
            if *stop {
                print_raw("\r\x1b[K");
                return;
            }
        }
    });
    let result = work();
    *done.0.lock().unwrap() = true;
    done.1.notify_all();
    let _ = spinner.join();
    result
}

/// Write text with control codes in it as it is, without a line break.
pub fn print_raw(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        assert_eq!(render_as("[bold red]x[/bold red] y", true), "\x1b[1;31mx\x1b[0m y");
        assert_eq!(render_as("[dim]a[red]b[/]c[/]", true), "\x1b[2ma\x1b[31mb\x1b[0m\x1b[2mc\x1b[0m");
        assert_eq!(render_as("[dim]a[/] [clip] [1/3]", false), "a [clip] [1/3]");
    }

    #[test]
    fn file_names_are_printed_as_they_are() {
        for name in ["[bold]x[/].mp4", r"C:\[red]\a.mp4", "a[/]b", r"end\"] {
            assert_eq!(render_as(&format!("[green]{}[/]", escape(name)), false), name);
        }
    }
}
