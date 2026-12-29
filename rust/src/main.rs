//! ratecap - compress video / audio / image to a target file size. Uses FFmpeg.
//!
//! Start reading in app.rs. Try `ratecap --help` for the command line options.

mod app;
mod avchd;
mod cli;
mod common;
mod compress;
mod console;
mod convert;
mod desktop;
mod ffmpeg;
mod media;
mod options;
mod progress;
mod prompts;
mod trim;
mod types;
mod youtube;

fn main() {
    std::process::exit(cli::main());
}
