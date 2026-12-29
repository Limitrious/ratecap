"""Compressing video, audio and images to a target file size."""
from __future__ import annotations

__lazy_modules__ = ["shutil", "tempfile"]

import math
import os
import shutil
import tempfile
from fractions import Fraction
from pathlib import Path

from .avchd import video_graph_args
from .common import FFmpegError, _float, _int, fmt_size, unique_path
from .ffmpeg import NULL_DEVICE, has_filter, run_ffmpeg
from .media import (
    alpha_plane, audio_stream, detect_type, get_duration, get_fps, is_hdr, is_interlaced, range_bytes, sar_factor,
    video_stream,
)
from .progress import UI

# ──────────────────────────────────────────────────────────────────────────────
# FORMATS - each one only appears for inputs it can actually be made from
#   kind: what the OUTPUT is (video / audio / image)
#   gpu: the codec name GPU encoders use for it, when there are any
# ──────────────────────────────────────────────────────────────────────────────
FORMATS = [
    {"name": "MP4",      "ext": ".mp4",  "kind": "video", "gpu": "h264", "group": "Moderate efficiency • Compatible with everything"},
    {"name": "HEVC MP4", "ext": ".mp4",  "kind": "video", "gpu": "hevc", "group": "High efficiency (H.265) • Phones, TVs and newer PCs"},
    {"name": "WebM",     "ext": ".webm", "kind": "video", "group": "High efficiency • Good compatibility"},
    {"name": "AV1 MKV",  "ext": ".mkv",  "kind": "video", "gpu": "av1", "group": "Ultra high efficiency (AV1) • Modern (Discord friendly)"},
    {"name": "MP3",      "ext": ".mp3",  "kind": "audio", "group": "Very poor efficiency • Universal"},
    {"name": "M4A",      "ext": ".m4a",  "kind": "audio", "group": "Moderate efficiency • Compatible with everything"},
    {"name": "OGG",      "ext": ".ogg",  "kind": "audio", "group": "High efficiency • Good compatibility"},
    {"name": "PNG/JPEG", "ext": ".png",  "kind": "image", "group": "Moderate efficiency • PNG if it fits, else JPEG"},
    {"name": "WebP",     "ext": ".webp", "kind": "image", "group": "High efficiency • Modern"},
    {"name": "AVIF",     "ext": ".avif", "kind": "image", "group": "Ultra high efficiency (AV1) • Modern browsers"},
]

COMPRESSION_LEVELS = ["fastest", "fast", "normal", "maximum"]

ADAPTIVE_MIN_SCALE = 0.7     # adaptive fps drops frames before letting resolution fall below 70%
ADAPTIVE_MIN_FPS = 24

# name -> (video codec, audio codec, family)
VIDEO_CODECS = {
    "MP4":      ("libx264",    "aac",     "x264"),
    "HEVC MP4": ("libx265",    "aac",     "x265"),
    "WebM":     ("libvpx-vp9", "libopus", "vp9"),
    "AV1 MKV":  ("libsvtav1",  "libopus", "svtav1"),
}
# minimum bits per pixel per frame we want before we start shrinking resolution (GPU families are e.g. h264_nvenc)
MIN_BPP = {"x264": 0.07, "x265": 0.05, "vp9": 0.06, "svtav1": 0.05, "h264": 0.09, "hevc": 0.065, "av1": 0.06}

# the encoders refuse to start above these, which a short clip with a big target would ask for
MAX_KBPS = {"x264": 1_000_000, "x265": 400_000, "vp9": 1_000_000, "svtav1": 100_000,
            "h264": 400_000, "hevc": 200_000, "av1": 200_000}

# name -> (audio codec, min kbps, max kbps)
AUDIO_CODECS = {
    "MP3": ("libmp3lame", 32, 320),
    "M4A": ("aac",        32, 320),
    "OGG": ("libopus",    24, 256),
}
# most kbps for a video's (stereo) soundtrack, more is not audible
SOUNDTRACK_MAX = {"aac": 256, "libopus": 192}

SOUND_MODES = ["keep", "even", "mute"]
# "even": first lift quiet parts and lower loud ones, then bring the whole to the loudness video sites use. loudnorm alone
# leaves quiet stretches quiet for many seconds after a loud one.
EVEN_FILTERS = "dynaudnorm=f=300:g=15:m=12,loudnorm=I=-14:TP=-1.5:LRA=7"

# what a file has to contain already to count as "in this format": (extensions, video codecs, audio codecs)
SAME_FORMAT = {
    "MP4":      ({".mp4", ".m4v"}, {"h264"}, {"aac"}),
    "HEVC MP4": ({".mp4", ".m4v"}, {"hevc"}, {"aac"}),
    "WebM":     ({".webm"}, {"vp9"}, {"opus", "vorbis"}),
    "AV1 MKV":  ({".mkv"}, {"av1"}, {"opus"}),
    "MP3":      ({".mp3"}, set(), {"mp3"}),
    "M4A":      ({".m4a"}, set(), {"aac"}),
    "OGG":      ({".ogg", ".oga", ".opus"}, set(), {"opus", "vorbis"}),
    "PNG/JPEG": ({".png", ".jpg", ".jpeg"}, {"png", "mjpeg"}, set()),
    "WebP":     ({".webp"}, {"webp"}, set()),
    "AVIF":     ({".avif"}, {"av1"}, set()),
}


def format_named(name: str) -> dict | None:
    return next((f for f in FORMATS if f["name"] == name), None)


def allowed_formats(kind: str, has_audio: bool) -> list:
    kinds = {"video"} | ({"audio"} if has_audio else set()) if kind == "video" else {kind}
    return [f for f in FORMATS if f["kind"] in kinds]


def family_value(table: dict, family: str):
    """Look up a CPU family ("x264") or a GPU one ("hevc_amf", listed under "hevc")."""
    return table[family.split("_")[0]]


def min_bpp(family: str) -> float:
    return family_value(MIN_BPP, family)


# ──────────────────────────────────────────────────────────────────────────────
# FILES THAT ALREADY FIT
# ──────────────────────────────────────────────────────────────────────────────

def already_fits(path: Path, info: dict, o: dict, burn: dict | None = None, trim: tuple | None = None) -> str | None:
    """Whether a file is under the target with nothing else to change about it.
    "keep": it can stay exactly as it is. "rewrap": only the container or the sound has to change, so the picture can be
    copied without re-encoding. None: it has to be encoded."""
    fmt = o["fmt"]
    if burn or trim or path.stat().st_size > o["target"] or detect_type(info) != fmt["kind"]:
        return None
    if fmt["kind"] != "audio" and o["saturation"] != 100:
        return None
    exts, vcodecs, acodecs = SAME_FORMAT[fmt["name"]]
    v, a = video_stream(info), audio_stream(info)
    if fmt["kind"] != "audio" and (v is None or v.get("codec_name") not in vcodecs):
        return None
    new_sound = a is not None and (o["sound"] == "even" or o["sound"] == "mute" and fmt["kind"] == "video")
    if new_sound and fmt["kind"] == "audio":
        return None
    if fmt["kind"] != "image" and a is not None and not new_sound and a.get("codec_name") not in acodecs:
        return None
    if fmt["kind"] == "video" and isinstance(o["fps"], Fraction) and o["fps"] < get_fps(v) * Fraction(99, 100):
        return None
    if fmt["kind"] == "video" and (fixed_scale(o["resolution"], _int(v.get("width"), 0), _int(v.get("height"), 0)) or 1) < 1:
        return None
    if path.suffix.lower() in exts and not (new_sound and fmt["kind"] == "video"):
        return "keep"
    if fmt["kind"] == "video" and v.get("pix_fmt") == "yuv420p" and not is_hdr(v) and not is_interlaced(path, v):
        return "rewrap"
    return None


def rewrap(inp: Path, dst_dir: Path, stem: str, o: dict, info: dict, ui: UI) -> Path | None:
    """Copy the picture into the chosen container, and the sound too unless it has to change. None if that didn't work out
    or came out over the target."""
    ext, a = o["fmt"]["ext"], audio_stream(info)
    sound, note = ["-map", "0:a:0?", "-c:a", "copy"], "already fits, not re-encoded"
    if a is not None and o["sound"] != "keep":
        note = "already fits, picture not re-encoded"
        sound = [] if o["sound"] == "mute" else ["-map", "0:a:0", *soundtrack_args(o, a, soundtrack_kbps(
            a, VIDEO_CODECS[o["fmt"]["name"]][1], 1e9))]
    extra = ["-movflags", "+faststart"] if ext == ".mp4" else []
    if o["fmt"]["name"] == "HEVC MP4":
        extra += ["-tag:v", "hvc1"]
    with tempfile.TemporaryDirectory(dir=dst_dir, prefix=".tmp_compress_") as td:
        out = Path(td) / f"out{ext}"
        ui.stage("Already fits · copying the picture without re-encoding")
        try:
            run_ffmpeg(["-i", str(inp), "-map", "0:v:0", "-dn", "-c:v", "copy", *sound, *extra, out],
                       ui, get_duration(info))
        except FFmpegError:
            return None
        if out.stat().st_size > o["target"]:
            return None
        ui.tag(note)
        dst = unique_path(dst_dir, stem, ext)
        os.replace(out, dst)
        return dst


def input_args(inp: Path, trim: tuple | None) -> list:
    """The input file, or only the (start, length) part of it."""
    return [*(["-ss", f"{trim[0]:.6f}", "-t", f"{trim[1]:.6f}"] if trim else []), "-i", str(inp)]


# ──────────────────────────────────────────────────────────────────────────────
# VIDEO
# ──────────────────────────────────────────────────────────────────────────────

def fixed_scale(resolution, w: int, h: int) -> float | None:
    """Resize factor for a chosen resolution, None when ratecap decides. 720 means 720p: the short side, so it is the same
    for upright phone videos. Never above 1."""
    if resolution == "auto":
        return None
    if resolution == "original" or min(w, h) <= resolution:
        return 1.0
    return (resolution + 0.01) / min(w, h)      # a hair more, because the sizes are rounded down to even numbers


def pick_fps(src: Fraction, mode, video_kbps: float, w: int, h: int, family: str) -> tuple:
    """Output frame rate for the chosen mode, plus a short note (may be empty)."""
    if mode in (None, "original"):
        return src, ""
    if mode == "auto":
        def scale_at(f):                # resolution factor the bitrate allows at frame rate f
            return math.sqrt(video_kbps * 1000 / (w * h * float(f) * min_bpp(family)))
        # only clean divisions (60 -> 30, 50 -> 25, 59.94 -> 29.97) so motion stays even
        ladder = [src / k for k in (1, 2, 4) if k == 1 or src / k >= ADAPTIVE_MIN_FPS]
        pick = ladder[-1]
        for f in ladder:
            if scale_at(f) >= ADAPTIVE_MIN_SCALE:
                pick = f
                break
        if pick == src:
            return src, ""
        return pick, f"{float(src):g} -> {float(pick):g} fps"
    if mode > src * Fraction(101, 100):
        return src, f"kept {float(src):g} fps (source is lower)"
    return mode, ""


def video_enc_args(family: str, vcodec: str, level: str, kbps: int, threads: int | None = None) -> list:
    i = COMPRESSION_LEVELS.index(level)
    a = ["-c:v", vcodec, "-b:v", f"{kbps}k", "-pix_fmt", "yuv420p"]
    if family == "x264":
        a += ["-preset", ("ultrafast", "veryfast", "medium", "veryslow")[i]]
    elif family == "x265":
        a += ["-preset", ("ultrafast", "veryfast", "medium", "slow")[i]]
    elif family == "vp9":
        a += ["-deadline", "good", "-cpu-used", str((5, 3, 2, 1)[i]), "-row-mt", "1"]
    elif family == "svtav1":
        a += ["-preset", str((12, 8, 5, 2)[i])]
    elif family.endswith("_nvenc"):
        a += ["-preset", ("p1", "p3", "p5", "p7")[i], "-rc", "vbr"]
    else:                           # AMD and Intel take nv12, and need a peak rate for variable bitrate
        a[a.index("yuv420p")] = "nv12"
        a += ["-maxrate", f"{kbps * 3 // 2}k", "-bufsize", f"{kbps * 2}k"]
        if family.endswith("_amf"):
            a += ["-usage", "transcoding", "-quality", ("speed", "speed", "balanced", "quality")[i], "-rc", "vbr_peak"]
        else:
            a += ["-preset", ("veryfast", "faster", "medium", "veryslow")[i]]
    # capped when several encodes run at once, so they share the CPU instead of fighting for it (x265: see below)
    if threads and family != "x265":
        a += ["-threads", str(threads)]
    return a


def x265_params(threads: int | None, pass_n: int = 0) -> list:
    """x265 takes these in its own way. The stats file is a plain name in ffmpeg's working folder, because a Windows
    path has a colon in it and that separates the parameters."""
    p = ["log-level=error"]
    if threads:
        p.append(f"pools={threads}")
    if pass_n:
        p += [f"pass={pass_n}", "stats=x265.log"]
    return ["-x265-params", ":".join(p)]


def scale_filter(factor: float) -> str:
    """Resize by `factor` to even dimensions. It works from the size of the picture that arrives (iw/ih), because
    ffmpeg turns phone videos upright first and then width and height are swapped compared to what ffprobe says."""
    return ":".join(["scale=" + f"w='max(2,trunc(iw*{factor!r}/2)*2)'", f"h='max(2,trunc(ih*{factor!r}/2)*2)'", "flags=lanczos"])


def tonemap_filters(v: dict) -> list:
    """HDR to normal (SDR, BT.709) color. setparams fills in what some files leave out about their colors."""
    return [f"setparams=color_primaries=bt2020:color_trc={v['color_transfer']}:colorspace=bt2020nc",
            "zscale=t=linear:npl=100", "format=gbrpf32le",
            "zscale=p=bt709", "tonemap=tonemap=hable:desat=0", "zscale=t=bt709:m=bt709:r=tv", "format=yuv420p",
            "sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA", "sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL"]


def soundtrack_kbps(a: dict | None, codec: str, budget_kbps: float) -> int:
    """Bitrate for a video's audio: 12% of the budget up to 128 kbps, then 6% up to what the codec can make use of.
    Never much above what the source has."""
    if a is None:
        return 0
    kbps = max(32, min(128, int(budget_kbps * 0.12)))
    if kbps == 128:
        kbps = max(128, min(SOUNDTRACK_MAX[codec], int(budget_kbps * 0.06)))
    src = _float(a.get("bit_rate"))
    return min(kbps, max(128, int(src / 1000))) if src else kbps


def soundtrack_args(o: dict, a: dict | None, kbps: int) -> list:
    """Encoder and filter arguments for a video's audio."""
    if a is None:
        return []
    return [*sound_filter_args(o, a), "-c:a", VIDEO_CODECS[o["fmt"]["name"]][1], "-b:a", f"{kbps}k",
            "-ac", str(min(2, _int(a.get("channels"), 2) or 2))]


def sound_filter_args(o: dict, a: dict, last: str = "") -> list:
    """-af for evening out the volume, followed by the `last` filter if there is one."""
    filters = [last] if last else []
    if o["sound"] == "even":
        rate = min(48000, _int(a.get("sample_rate"), 48000) or 48000)       # loudnorm puts out 192 kHz
        filters = [EVEN_FILTERS, f"aresample={rate}", *filters]
    return ["-af", ",".join(filters)] if filters else []


def next_kbps(points: list, goal: int, audio_bytes: float) -> int:
    """The bitrate to try next. points: (size, kbps) of the tries so far, the latest one last."""
    over = sorted(p for p in points if p[0] > goal)
    under = [p for p in points if p[0] <= goal]
    video = lambda size: max(size - audio_bytes, 1)     # only this part follows the bitrate
    # more careful each time it comes out too big, unless a smaller one is there already
    aim = 0.975 if under else {0: 0.975, 1: 0.975, 2: 0.95}.get(len(over), 0.90)
    want = max(goal * aim - audio_bytes, 1)
    if under and over:
        # one on each side: go in between, as size does not always follow the bitrate evenly
        (lo, lo_kbps), (hi, hi_kbps) = max(under), over[0]
        if lo_kbps < hi_kbps and video(lo) < want:
            return int(lo_kbps + (hi_kbps - lo_kbps) * (want - video(lo)) / (video(hi) - video(lo)))
    elif len(over) > 1 and over[0][1] < over[1][1]:
        # too big twice: see how much the lower bitrate helped (VP9 close to its limit hardly gets smaller)
        (a, a_kbps), (b, b_kbps) = over[:2]
        slope = math.log(video(b) / video(a)) / math.log(b_kbps / a_kbps)
        return int(a_kbps * max(0.5, (want / video(a)) ** (1 / min(1.0, max(0.35, slope)))))
    size, kbps = points[-1]
    return int(kbps * want / video(size))


def compress_video(inp: Path, dst_dir: Path, stem: str, o: dict, info: dict, ui: UI, burn: dict | None = None,
                   threads: int | None = None, trim: tuple | None = None) -> Path:
    fmt, level, target = o["fmt"], o["level"], o["target"]
    v, a = video_stream(info), audio_stream(info)
    if v is None:
        raise RuntimeError("No video stream in this file")
    if o["sound"] == "mute":
        a = None
    duration = trim[1] if trim else get_duration(info)

    # ── codec ──
    vcodec, acodec, family = VIDEO_CODECS[fmt["name"]]
    gpu = o["encoder"] != "cpu" and bool(fmt.get("gpu"))
    if gpu:
        vcodec = family = f"{fmt['gpu']}_{o['encoder']}"
    two_pass = o["two_pass"] and not gpu
    max_kbps = family_value(MAX_KBPS, family)

    # ── bitrate budget (3% kept back for container overhead) ──
    budget_kbps = target * 8 / 1000 / duration * 0.97
    audio_kbps = soundtrack_kbps(a, acodec, budget_kbps)
    video_kbps = int(budget_kbps - audio_kbps)
    if video_kbps < 30:
        raise RuntimeError(f"{fmt_size(target)} is too small for {duration:.0f}s of video - pick a bigger target")
    video_kbps = min(video_kbps, max_kbps)

    # ── resolution: shrink only as far as needed to keep enough bits per pixel ──
    w, h = _int(v.get("width"), 1920), _int(v.get("height"), 1080)
    sar_filter = None
    if burn:                    # anamorphic clips (for example 1440x1080) need square pixels for the text to look right
        f = sar_factor(v)
        if f != 1.0:
            w = max(2, round(w * f / 2) * 2)
            sar_filter = f"scale={w}:{h},setsar=1"
    src_fps = get_fps(v)
    fixed = fixed_scale(o["resolution"], w, h)
    out_fps, fps_note = pick_fps(src_fps, o["fps"], video_kbps, w * (fixed or 1), h * (fixed or 1), family)
    if fps_note:
        ui.tag(fps_note)
    factor = math.sqrt(video_kbps * 1000 / (w * h * min(float(out_fps), 120.0) * min_bpp(family)))
    factor = min(1.0, max(factor, min(1.0, 240 / min(w, h))))     # never below 240p short side, never upscale
    if fixed is not None:
        if factor < fixed * 0.5:
            ui.note(f"[yellow]  {ui.name}: {round(min(w, h) * fixed)}p is a lot for {fmt_size(target)}, it may look blocky "
                    f"(automatic would pick about {round(min(w, h) * factor)}p)[/yellow]")
        if isinstance(o["resolution"], int) and o["resolution"] > min(w, h):
            ui.tag(f"kept {min(w, h)}p (source is smaller)")
        factor = fixed
    new_w, new_h = max(2, int(w * factor) // 2 * 2), max(2, int(h * factor) // 2 * 2)

    # ── never make a file bigger than it was: a small source lowers the bitrate (not the resolution) ──
    goal, capped = target, False
    src_size = range_bytes(inp, *trim) if trim else inp.stat().st_size
    if src_size and src_size < target:
        goal, capped = src_size, True
        budget_kbps = goal * 8 / 1000 / duration * 0.95
        audio_kbps = min(audio_kbps, max(32, int(budget_kbps * 0.35))) if a else 0
        video_kbps = min(video_kbps, max(30, int(budget_kbps - audio_kbps)))
    audio_bytes = audio_kbps * 1000 / 8 * duration

    pre, post, color = [], [], []
    if is_interlaced(inp, v):
        pre.append("bwdif=mode=send_frame:parity=auto:deint=interlaced")
        ui.tag("deinterlaced")
    if sar_filter:
        pre.append(sar_filter)
    if out_fps != src_fps:
        post.append(f"fps={out_fps.numerator}/{out_fps.denominator}")
    if (new_w, new_h) != (w, h):
        post.append(scale_filter(factor))
    if is_hdr(v):
        if has_filter("zscale") and has_filter("tonemap"):
            post += tonemap_filters(v)
            color = ["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709"]
            ui.tag("HDR to normal color")
        else:
            ui.once("hdr", "[yellow]This ffmpeg can't convert HDR (no zscale filter), colors may look wrong. "
                           "The full build from gyan.dev has it.[/yellow]")
    if o["saturation"] != 100:
        post.append(f"eq=saturation={o['saturation'] / 100:.2f}")
    # the frame rate mode must be the same in both passes: left alone, pass 1 (null output) and pass 2 (MP4) pick
    # different ones, and a single extra frame makes x264 fail or ffmpeg freeze (seen with MKV files)
    # the date is burned in at full resolution, then scaled together with the picture
    src = [*input_args(inp, trim), *video_graph_args(pre, burn, post, w, h), *(["-map", "0:a:0"] if a else []), "-dn", *color,
           "-fps_mode", "cfr" if fmt["ext"] == ".mp4" else "vfr"]
    audio_args = soundtrack_args(o, a, audio_kbps)
    mux_args = ["-movflags", "+faststart"] if fmt["ext"] == ".mp4" else []
    if fmt["name"] == "HEVC MP4":
        mux_args += ["-tag:v", "hvc1"]      # Apple players only open HEVC with this tag

    with tempfile.TemporaryDirectory(dir=dst_dir, prefix=".tmp_compress_") as td:
        td = Path(td)
        if burn:
            shutil.copy(burn["font"], td / "font.ttf")
        log = str(td / "pass")

        def encode(kbps: int, out: Path | None, pass_n: int) -> None:
            """One ffmpeg run. pass_n is 0 for single pass; the first of two passes has no output file."""
            args = [*src, *video_enc_args(family, vcodec, level, kbps, threads)]
            if family == "x265":
                args += x265_params(threads, pass_n)
            elif pass_n:
                args += ["-pass", str(pass_n), "-passlogfile", log]
            # the first pass has to read the audio too: MPEG-TS (.MTS) times start at the first stream in use, so without
            # it the picture could start a frame earlier or later than in the second pass, which x264 can't handle
            args += [*(["-c:a", "copy"] if a else []), "-f", "null", NULL_DEVICE] if out is None else \
                    [*audio_args, *mux_args, out]
            run_ffmpeg(args, ui, duration, cwd=td)

        stats_ready = False
        tries = []                      # (size, path)
        points = []                     # (size, kbps), only of the current way of encoding
        kbps = video_kbps
        max_tries = 7 if family == "svtav1" else 4      # its sizes are hard to predict
        attempt = 0

        while True:
            attempt += 1
            out_try = td / f"try{attempt}{fmt['ext']}"
            tag = f"Try {attempt}/{max_tries}"

            if two_pass and (not stats_ready or family == "svtav1"):
                ui.stage(f"{tag} · pass 1/2")
                try:
                    encode(kbps, None, 1)
                    stats_ready = True
                except FFmpegError:
                    ui.once("no2pass", "[yellow]2-pass is not supported by this encoder/build, using single pass[/yellow]")
                    two_pass = False

            ui.stage(f"{tag}{' · pass 2/2' if two_pass else ''} · {kbps} kbps")
            try:
                encode(kbps, out_try, 2 if two_pass else 0)
            except FFmpegError:
                if not two_pass:
                    raise
                ui.once("pass2", "[yellow]The second pass failed, trying again with single pass[/yellow]")
                two_pass = False
                ui.stage(f"{tag} · {kbps} kbps")
                encode(kbps, out_try, 0)

            size = out_try.stat().st_size
            tries.append((size, out_try))
            points.append((size, kbps))
            if size <= goal and (capped or size >= goal * 0.93):
                break                                   # close enough, under the limit
            if len(points) > 1 and size < goal and kbps > points[-2][1] and size < points[-2][0] * 1.02:
                break                                   # more bitrate changes nothing, the picture is as good as it gets
            if attempt == max_tries:
                if attempt > 4 or any(t[0] <= goal for t in tries):
                    break
                max_tries = 6                           # nothing fits yet: two more

            if two_pass and family == "svtav1" and attempt > 3 and not 0.75 < size / goal < 1.25:
                # depending on its version, 2-pass SVT-AV1 jumps from far too small to far too big at some bitrate.
                # Single pass follows the bitrate better then
                two_pass, points, new_kbps = False, [], video_kbps
            else:
                new_kbps = min(next_kbps(points, goal, audio_bytes), max_kbps)
                if new_kbps < 30 or new_kbps == kbps:
                    break
            kbps = new_kbps
            ui.note(f"[dim]  {ui.name}: {tag}: {fmt_size(size)} ({size / goal:.0%} of "
                    f"{'the original' if capped else 'target'}), trying again at {kbps} kbps[/dim]")

        fits = [t for t in tries if t[0] <= goal]
        chosen = max(fits) if fits else min(tries)
        ui.tag(f"{chosen[0] / target:.0%} of target")
        if chosen[0] > target:
            ui.note(f"[yellow]Could not get under {fmt_size(target)} "
                    f"(best: {fmt_size(chosen[0])}) - try a bigger target or lower resolution[/yellow]")
        dst = unique_path(dst_dir, stem, fmt["ext"])
        os.replace(chosen[1], dst)
        if burn:
            st = inp.stat()
            os.utime(dst, (st.st_atime, st.st_mtime))      # keep the recording time as the file date
        return dst


# ──────────────────────────────────────────────────────────────────────────────
# AUDIO
# ──────────────────────────────────────────────────────────────────────────────

def compress_audio(inp: Path, dst_dir: Path, stem: str, o: dict, info: dict, ui: UI,
                   trim: tuple | None = None) -> Path:
    fmt, target_bytes = o["fmt"], o["target"]
    duration = trim[1] if trim else get_duration(info)
    codec, lo, hi = AUDIO_CODECS[fmt["name"]]

    kbps = int(target_bytes * 8 / 1000 / duration * 0.97)
    a = audio_stream(info)
    if a is None:
        raise RuntimeError("This file has no audio stream")
    src_kbps = _float(a.get("bit_rate"))
    if src_kbps:
        kbps = min(kbps, max(lo, int(src_kbps / 1000)))      # no point going above the source
    kbps = max(lo, min(hi, kbps))

    mux = ["-movflags", "+faststart"] if fmt["ext"] == ".m4a" else []
    # libopus refuses the 5.1(side) layout that AC-3 uses, so let ffmpeg rename it to a layout it knows
    af = sound_filter_args(o, a, "aformat=channel_layouts=mono|stereo|3.0|quad|5.0|5.1|6.1|7.1" if codec == "libopus" else "")
    with tempfile.TemporaryDirectory(dir=dst_dir, prefix=".tmp_compress_") as td:
        out_try = Path(td) / f"out{fmt['ext']}"
        for attempt in range(1, 4):
            ui.stage(f"Encoding · {kbps} kbps")
            run_ffmpeg([*input_args(inp, trim), "-map", "0:a:0", "-vn", "-sn", *af, "-c:a", codec,
                        "-b:a", f"{kbps}k", *mux, out_try], ui, duration)
            size = out_try.stat().st_size
            if size <= target_bytes:
                break
            new_kbps = max(lo, int(kbps * target_bytes * 0.97 / size))
            if new_kbps >= kbps:                              # already at the codec minimum
                ui.note(f"[yellow]Smallest possible is {fmt_size(size)} - can't reach {fmt_size(target_bytes)}[/yellow]")
                break
            kbps = new_kbps
        else:
            ui.note(f"[yellow]Could not get under {fmt_size(target_bytes)} (best: {fmt_size(size)})[/yellow]")
        dst = unique_path(dst_dir, stem, fmt["ext"])
        os.replace(out_try, dst)
        return dst


def compress_image(inp: Path, dst_dir: Path, stem: str, o: dict, info: dict, ui: UI) -> Path:
    fmt, level, saturation = o["fmt"], o["level"], o["saturation"]
    target_bytes = target = o["target"]
    src_size = inp.stat().st_size
    if inp.suffix.lower() in SAME_FORMAT[fmt["name"]][0] and src_size < target:
        target_bytes = src_size             # same format again: never make it bigger than it was
    li = COMPRESSION_LEVELS.index(level)
    v = video_stream(info)
    w, h = _int(v.get("width"), 1920), _int(v.get("height"), 1080)
    name = fmt["name"]
    alpha = alpha_plane(inp, info)          # None for a picture without see-through parts

    # codec settings: qualities are ordered BEST → WORST
    if name == "WebP":
        ext, qs = ".webp", list(range(100, 4, -3))
        enc = lambda q: ["-c:v", "libwebp", "-quality", str(q), "-compression_level", str((0, 2, 4, 6)[li])]
    elif name == "AVIF":
        ext, qs = ".avif", list(range(10, 64, 2))
        enc = lambda q: ["-c:v", "libaom-av1", "-still-picture", "1", "-cpu-used", str((8, 6, 4, 2)[li]),
                         "-crf", str(q), "-b:v", "0", "-pix_fmt", "yuv420p"]
    else:  # PNG/JPEG → JPEG
        ext, qs = ".jpg", list(range(2, 32))
        enc = lambda q: ["-c:v", "mjpeg", "-q:v", str(q), "-pix_fmt", "yuvj420p"]

    def encode(scale: float, codec_args: list, out: Path) -> int:
        nw, nh = max(2, int(w * scale) // 2 * 2), max(2, int(h * scale) // 2 * 2)
        if alpha:
            run_ffmpeg(["-i", str(inp), *alpha_args(scale if (nw, nh) != (w, h) else 1.0, codec_args), out])
            return out.stat().st_size
        vf = []
        if (nw, nh) != (w, h):
            vf.append(scale_filter(scale))
        if saturation != 100:
            vf.append(f"eq=saturation={saturation / 100:.2f}")
        run_ffmpeg(["-i", str(inp), "-map", "0:v:0", "-frames:v", "1",
                    *(["-vf", ",".join(vf)] if vf else []), *codec_args, out])
        return out.stat().st_size

    def alpha_args(scale: float, codec_args: list) -> list:
        """The same for a transparent picture. eq can't handle transparency, hue does the same to the colors. Resizing goes
        through premultiplied colors, or the invisible color of see-through pixels would show up as a dark edge."""
        chain = ["[0:v:0][0:v:1]alphamerge"] if alpha == "separate" else []
        if saturation != 100:
            chain += ["format=yuva444p", f"hue=s={saturation / 100:.2f}"]
        if scale != 1.0:
            chain += ["format=gbrap", "premultiply=inplace=1", scale_filter(scale), "unpremultiply=inplace=1"]
        if chain:
            chain.append("format=rgba")
        graph = ",".join(chain) or "null"
        if name != "AVIF":
            return ["-filter_complex", f"{graph}[out]", "-map", "[out]", "-frames:v", "1", *codec_args]
        return ["-filter_complex", f"{graph},split[color][full];[full]alphaextract,"
                "setparams=range=pc:colorspace=bt709[alpha]", "-map", "[color]",
                "-map", "[alpha]", "-frames:v", "1", *codec_args, "-pix_fmt:v:1", "gray"]     # AVIF keeps it as a second picture

    with tempfile.TemporaryDirectory(dir=dst_dir, prefix=".tmp_compress_") as td:
        td = Path(td)
        n = 0

        def finish(path: Path, final_ext: str) -> Path:
            dst = unique_path(dst_dir, stem, final_ext)
            os.replace(path, dst)
            return dst

        if name == "PNG/JPEG":                      # lossless first - keep it if it already fits
            ui.stage("Trying lossless PNG")
            png = td / "try.png"
            size = encode(1.0, ["-c:v", "png"], png)
            if size <= (target if alpha else target_bytes):
                return finish(png, ".png")
            if alpha:                               # JPEG can't be transparent, so make the PNG smaller instead
                fits, too_big, scale = None, 1.0, 1.0       # the largest scale that fits, the smallest that doesn't
                for _ in range(8):
                    scale *= math.sqrt(target / size) * 0.98
                    if not (fits[0] if fits else 0) < scale < too_big:      # sizes don't follow the scale exactly
                        scale = ((fits[0] if fits else 0) + too_big) / 2
                    if min(w, h) * scale < 2:
                        break
                    n += 1
                    ui.stage(f"Transparent PNG · scale {scale:.0%}")
                    size = encode(scale, ["-c:v", "png"], td / f"try{n}.png")
                    if size > target:
                        too_big = scale
                        continue
                    fits = scale, td / f"try{n}.png"
                    if size >= target * 0.9:
                        break
                if fits is None:
                    raise RuntimeError(f"Could not get the image under {fmt_size(target)}")
                ui.note(f"[yellow]  {ui.name}: resized to {fits[0]:.0%} to fit {fmt_size(target)} and stay transparent. "
                        "WebP or AVIF would keep it larger[/yellow]")
                return finish(fits[1], ".png")

        scale = 1.0
        for round_ in range(1, 8):
            lo_i, hi_i = 0, len(qs) - 1
            best = None
            best_i = 0
            smallest = None
            while lo_i <= hi_i:
                mid = (lo_i + hi_i) // 2
                n += 1
                ui.stage(f"Round {round_} · scale {scale:.0%} · quality step {mid + 1}/{len(qs)}")
                out_try = td / f"try{n}{ext}"
                size = encode(scale, enc(qs[mid]), out_try)
                smallest = size if smallest is None else min(smallest, size)
                if size <= target_bytes:
                    best, best_i = out_try, mid
                    hi_i = mid - 1                  # fits → try better quality
                else:
                    lo_i = mid + 1
            if best:
                if scale < 0.999:
                    ui.note(f"[yellow]Image was resized to {scale:.0%} to fit {fmt_size(target)}[/yellow]")
                if best_i >= len(qs) * 0.8:
                    ui.note("[yellow]Quality is very low to fit this target, result may look degraded[/yellow]")
                return finish(best, ext)
            scale *= max(0.3, min(0.9, math.sqrt(target_bytes / smallest) * 0.95))   # nothing fit → shrink

        raise RuntimeError(f"Could not get the image under {fmt_size(target)}")


def save_part(path: Path, dest: Path, info: dict, ui: UI, trim: tuple) -> Path:
    """Only the trimmed part, without a size limit. Sound is copied as it is. Video has to be encoded again to start on
    exactly the chosen frame (a copy can only start at a keyframe), so that is done in very high quality."""
    v, a, stem = video_stream(info), audio_stream(info), path.stem + "_trimmed"
    part = ["-ss", f"{trim[0]:.6f}", "-t", f"{trim[1]:.6f}", "-i", str(path)]
    if v is None:
        ext, args = path.suffix.lower(), ["-map", "0:a:0", "-c", "copy"]
        if ext == ".flac":
            args[-1] = "flac"       # just as lossless, and a copy would still claim the old length
    else:
        ext, filters, color = ".mp4", [], []
        if is_interlaced(path, v):
            filters.append("bwdif=mode=send_frame:parity=auto:deint=interlaced")
            ui.tag("deinterlaced")
        if is_hdr(v) and has_filter("zscale") and has_filter("tonemap"):
            filters += tonemap_filters(v)
            color = ["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709"]
            ui.tag("HDR to normal color")
        filters.append("scale='trunc(iw/2)*2':'trunc(ih/2)*2'")     # H.264 needs even sizes
        args = ["-map", "0:v:0", "-vf", ",".join(filters), "-c:v", "libx264", "-crf", "17", "-preset", "fast",
                "-pix_fmt", "yuv420p", *color, "-movflags", "+faststart"]
        if a is not None:
            args += ["-map", "0:a:0", "-c:a", "aac", "-b:a", "256k", "-ac", str(min(2, _int(a.get("channels"), 2) or 2))]
    with tempfile.TemporaryDirectory(dir=dest, prefix=".tmp_trim_") as td:
        out = Path(td) / f"out{ext}"
        ui.stage("saving the part")
        run_ffmpeg([*part, *args, "-dn", out], ui, trim[1])
        dst = unique_path(dest, stem, ext)
        os.replace(out, dst)
    return dst


def compress_one(path: Path, dest: Path, o: dict, info: dict, ui: UI, burn: dict | None = None,
                 threads: int | None = None, trim: tuple | None = None) -> Path:
    kind, stem = o["fmt"]["kind"], path.stem + "_compressed"
    if kind == "audio":
        return compress_audio(path, dest, stem, o, info, ui, trim)
    if kind == "image":
        return compress_image(path, dest, stem, o, info, ui)
    if already_fits(path, info, o, burn, trim) == "rewrap":
        dst = rewrap(path, dest, stem, o, info, ui)
        if dst:
            return dst
    try:
        return compress_video(path, dest, stem, o, info, ui, burn, threads, trim)
    except FFmpegError:
        if o["encoder"] == "cpu" or not o["fmt"].get("gpu"):
            raise
        ui.once("gpu", "[yellow]The GPU encoder failed (too many at once, or a video it can't take), "
                       "using the CPU for that[/yellow]")
        return compress_video(path, dest, stem, {**o, "encoder": "cpu"}, info, ui, burn, threads, trim)
