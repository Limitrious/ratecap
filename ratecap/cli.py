"""Starting ratecap: with nothing (menus), with files dragged onto it (menus for those files), or as a command."""
from __future__ import annotations

__lazy_modules__ = ["argparse"]

import argparse
import os
import sys

from rich.markup import escape

from . import __version__, app, desktop
from .common import MIB, console, fmt_duration, load_config, parse_size, parse_time, to_path
from .compress import COMPRESSION_LEVELS, FORMATS, SOUND_MODES, allowed_formats, format_named
from .ffmpeg import GPU_VENDORS, check_ffmpeg
from .media import KIND_NOUN, audio_stream
from .options import check_encoder, last_opts, make_trim, parse_fps, parse_resolution, presets_for
from .youtube import parse_link

# what to type for each output format
FORMAT_NAMES = {f["name"].lower().split("/")[0].replace(" ", "-"): f["name"] for f in FORMATS}
FORMAT_NAMES.update({"hevc": "HEVC MP4", "av1": "AV1 MKV", "jpg": "PNG/JPEG", "jpeg": "PNG/JPEG"})
DEFAULT_FORMAT = {"video": "MP4", "audio": "M4A", "image": "PNG/JPEG"}


def _checked(parse, what: str):
    def check(text: str):
        val = parse(text)
        if val is None:
            raise argparse.ArgumentTypeError(f"{text!r} is not {what}")
        return val
    return check


def _percent(text: str) -> float | None:
    try:
        n = float(text.rstrip("%"))
    except ValueError:
        return None
    return n if 0 <= n <= 200 else None


def _positive(text: str) -> int | None:
    return int(text) if text.isdigit() and int(text) > 0 else None


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="main.py", description="Fit video, photos and audio into a file size. Without options you get the menus.",
        epilog="example: main.py clip.mp4 --size 25 --start 0:10 --end 0:40")
    p.add_argument("inputs", nargs="*", metavar="FILE", help="files, folders or a YouTube link")
    p.add_argument("--version", action="version", version=f"ratecap {__version__}")
    p.add_argument("--add-to-send-to", action="store_true", help='Windows: add ratecap to the right-click "Send to" menu')
    g = p.add_argument_group("run without any questions")
    g.add_argument("--size", type=_checked(parse_size, "a size like 25, 1.5 or 500KB"), help="target size: 25 (MiB), 1.5, 500KB")
    g.add_argument("--preset", help="use a preset by its name")
    g.add_argument("--last", action="store_true", help="use the settings from last time")
    g.add_argument("--convert", choices=["mp4", "mkv"], help="change the container without re-encoding (video)")
    g = p.add_argument_group("details, together with one of those")
    g.add_argument("--format", choices=sorted(FORMAT_NAMES), help="output format")
    g.add_argument("--level", choices=COMPRESSION_LEVELS, help="speed against quality")
    g.add_argument("--encoder", choices=["cpu", *GPU_VENDORS], help="CPU or a GPU: nvenc = NVIDIA, amf = AMD, qsv = Intel")
    g.add_argument("--single-pass", action="store_true", help="skip the first of the two passes")
    g.add_argument("--resolution", type=_checked(parse_resolution, "a resolution like 720p"),
                   help="auto, original or a height like 1080p or 720p (video)")
    g.add_argument("--fps", type=_checked(parse_fps, "a frame rate like 30 or 29.97"), help="original, auto or a rate")
    g.add_argument("--saturation", type=_checked(_percent, "a percentage from 0 to 200"), help="0 to 200, 100 = unchanged")
    g.add_argument("--sound", choices=SOUND_MODES, help="keep it, even out the volume, or mute (video)")
    g.add_argument("--start", type=_checked(parse_time, "a time like 1:23"), help="keep only from here (one file)")
    g.add_argument("--end", type=_checked(parse_time, "a time like 1:23"), help="...to here")
    g.add_argument("--no-verify", action="store_true", help="with --convert: don't compare the result with the original")
    g.add_argument("--kind", choices=list(KIND_NOUN), help="which files to take from a mixed folder")
    g.add_argument("--jobs", type=_checked(_positive, "a whole number above 0"), default=1, help="files at once (default 1)")
    g.add_argument("--output", help="output folder, for this run only")
    return p


def build_opts(a: argparse.Namespace, kind: str, has_audio: bool, config: dict) -> dict:
    """Compress options from the command line. ValueError says what's wrong with them."""
    if a.preset:
        o = next((o for n, o in presets_for(config, kind, has_audio) if n.lower() == a.preset.lower()), None)
        if o is None:
            names = ", ".join(n for n, _ in presets_for(config, kind, has_audio))
            raise ValueError(f"there is no preset called {a.preset!r} for {KIND_NOUN[kind]} (there is: {names})")
    elif a.last:
        o = last_opts(config, kind, has_audio)
        if o is None:
            raise ValueError(f"there are no settings from last time for {KIND_NOUN[kind]} yet")
    else:
        o = {"target": 25 * MIB, "fmt": format_named(DEFAULT_FORMAT[kind]), "level": "normal", "encoder": "cpu",
             "two_pass": True, "resolution": "auto", "fps": "original", "saturation": 100.0, "sound": "keep"}
    o = dict(o)
    if a.format:
        o["fmt"] = format_named(FORMAT_NAMES[a.format])
        if o["fmt"] not in allowed_formats(kind, has_audio):
            raise ValueError(f"{KIND_NOUN[kind]} can't be saved as {o['fmt']['name']}")
        if not o["fmt"].get("gpu"):
            o["encoder"] = "cpu"
    out = o["fmt"]["kind"]
    if a.resolution is not None and out != "video":
        raise ValueError("--resolution is for videos")
    if a.sound == "mute" and out != "video" or a.sound and out == "image":
        raise ValueError(f"--sound {a.sound} doesn't work with {o['fmt']['name']}")
    if o["sound"] == "mute" and out != "video":         # from a preset, with another --format
        o["sound"] = "keep"
    for key, val in (("target", a.size), ("level", a.level), ("resolution", a.resolution), ("fps", a.fps),
                     ("saturation", a.saturation), ("sound", a.sound)):
        if val is not None:
            o[key] = val
    if a.encoder:
        if a.encoder != "cpu" and not o["fmt"].get("gpu"):
            raise ValueError(f"no GPU encoder is supported for {o['fmt']['name']}")
        o["encoder"] = a.encoder
    if a.single_pass:
        o["two_pass"] = False
    return check_encoder(o)


def run_command(a: argparse.Namespace) -> int:
    """Everything is on the command line: no questions. 0 = all good, 1 = some files failed, 2 = can't start."""
    def stop(message: str) -> int:
        console.print(f"[red]{escape(message)}[/red]")
        return 2

    if any(parse_link(x) for x in a.inputs):
        return stop("YouTube links need the menus: start ratecap with only the link")
    check_ffmpeg()
    config = load_config()
    out_folder = to_path(a.output) if a.output else app.output_folder(config)
    src = app.read_source(a.inputs, out_folder, kind=a.kind, quiet=True)
    if src is None:
        return 2
    if a.convert:
        if src.kind != "video":
            return stop("only videos can be converted without re-encoding")
        job = app.make_job("convert", src, out_folder, convert={
            "container": a.convert, "audio": "keep", "verify": not a.no_verify})
    else:
        try:
            opts = build_opts(a, src.kind, src.several or audio_stream(src.info) is not None, config)
        except ValueError as e:
            return stop(str(e))
        trim = None
        if a.start is not None or a.end is not None:
            duration = app.single_duration(src)
            if duration is None:
                return stop("--start and --end work on one video or audio file at a time")
            trim = make_trim(a.start or 0.0, duration if a.end is None else a.end, duration)
            if trim is None:
                return stop(f"--end has to come after --start, inside the file (it is {fmt_duration(duration)} long)")
        job = app.make_job("compress", src, out_folder, opts=opts, trim=trim)
    job.workers = min(a.jobs, 16)
    _, failures = app.process(job)
    return 1 if failures else 0


def main(argv: list | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    parser = build_parser()
    a = parser.parse_args(argv)
    code = 1
    try:
        if a.add_to_send_to:
            link = desktop.add_to_send_to()
            console.print(f"[green]Added.[/] Right-click a file, then Send to > ratecap.\n[dim]To remove it, delete {escape(link)}[/]"
                          if link else "[red]Couldn't add it (this only works on Windows)[/red]")
            code = 0
            return 0 if link else 2
        if a.size or a.preset or a.last or a.convert:
            if not a.inputs:
                parser.error("say which file to process")
            code = 0                                # no waiting for Enter in scripts
            return run_command(a)
        extra = [x for x in argv if x.startswith("--") and x != "--"]
        if extra:
            parser.error(f"{extra[0].split('=')[0]} needs --size, --preset, --last or --convert as well")
        app.interactive(a.inputs or None)
        code = 0
    except KeyboardInterrupt:
        console.print("\n[yellow]Cancelled[/yellow]")
        code = 130
    except Exception as e:
        console.print(f"\n[bold red]Unexpected error:[/] {escape(str(e))}")
    finally:
        if code == 1 and a.inputs and os.name == "nt" and sys.stdin.isatty():
            input("Press Enter to close")           # files were dropped on the icon: the window would vanish
    return code
