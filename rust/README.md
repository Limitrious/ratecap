# ratecap in Rust

The Rust version of [ratecap](../README.md): one small program instead of Python and its packages. It has the same menus,
options and results as the Python version, and the main README describes them.

## What it needs

- `ffmpeg`, `ffprobe` and `ffplay` in PATH. The full build is best (`winget install Gyan.FFmpeg`).
- For YouTube links: `yt-dlp-rs` or `yt-dlp` in PATH, and Deno or Node.js. Every copy in PATH is tried until one works, `yt-dlp-rs` first.

## Build

```
cargo build --release
```

The program is then `target/release/ratecap.exe` (`target/release/ratecap` on Linux). On Linux it can also be built for Windows:

```
rustup target add x86_64-pc-windows-gnu      # also needs mingw-w64
cargo build --release --target x86_64-pc-windows-gnu
```

## Use

Start `ratecap.exe` for the menus, drop files on it, or give it a command:

```
ratecap video.mp4 --size 10
ratecap D:\clips --size 25 --format hevc --jobs 2
ratecap clip.mp4 --size 8 --start 0:10 --end 0:25
ratecap --help
```

## Settings and output

`config.json` and the `output` folder are next to the program. To use your settings and presets from the Python version, copy its
`config.json` there. The environment variable `RATECAP_HOME` picks another folder.

## Files

| File | What it does |
| --- | --- |
| `src/app.rs` | The menus and the job flow |
| `src/cli.rs` | Command line options |
| `src/options.rs` | Settings menu and presets |
| `src/prompts.rs`, `src/progress.rs`, `src/console.rs` | Questions, progress bars and colored text |
| `src/ffmpeg.rs` | Runs the FFmpeg programs |
| `src/media.rs` | Reads what is in a file |
| `src/compress.rs` | Compresses video, photos and audio to a size |
| `src/convert.rs` | Changes the format without losing quality |
| `src/avchd.rs` | Camcorder clips (.MTS) and their date |
| `src/trim.rs` | The trim screen |
| `src/youtube.rs` | YouTube downloads |
| `src/desktop.rs` | Opening folders, clipboard, Send to menu |
| `src/common.rs`, `src/types.rs` | Shared helpers and types |

## Tests

```
cargo test
```

`tests/program.rs` runs the finished program on small generated clips and needs the full FFmpeg build.
