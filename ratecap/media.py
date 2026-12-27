"""Looking at files: ffprobe, what kind of media something is, and finding media in folders."""
from __future__ import annotations

__lazy_modules__ = ["json", "re"]

import json
import re
import subprocess
from concurrent.futures import ThreadPoolExecutor
from fractions import Fraction
from pathlib import Path

from .common import _float, _int, cpu_count, fmt_bytes, fmt_duration, fmt_rate
from .ffmpeg import NULL_DEVICE

# bulk folder scan (.ts is left out on purpose, it matches TypeScript files)
VIDEO_EXTS = {".mts", ".m2ts", ".m2t", ".mp4", ".m4v", ".mov", ".mkv", ".avi", ".mpg", ".mpeg",
              ".wmv", ".webm", ".3gp", ".flv", ".mxf"}


IMAGE_EXTS = {".png", ".jpg", ".jpeg", ".webp", ".avif", ".bmp", ".tif", ".tiff"}
AUDIO_EXTS = {".mp3", ".m4a", ".aac", ".ogg", ".oga", ".opus", ".flac", ".wav", ".wma", ".aiff", ".aif", ".ac3"}
KIND_NOUN = {"video": "videos", "image": "photos", "audio": "audio files"}

HDR_TRANSFERS = {"smpte2084": "HDR10", "arib-std-b67": "HLG"}


def get_media_info(path: Path) -> dict:
    r = subprocess.run(
        ["ffprobe", "-v", "error", "-print_format", "json", "-show_format", "-show_streams", str(path)],
        capture_output=True, text=True, encoding="utf-8", errors="replace", check=True,
    )
    return json.loads(r.stdout)


def probe_files(files: list) -> dict:
    """get_media_info for many files, several at once: {file: info, or None if ffprobe can't read it}."""
    def probe(path: Path) -> dict | None:
        try:
            return get_media_info(path)
        except (subprocess.CalledProcessError, ValueError):
            return None

    files = list(dict.fromkeys(files))          # drop duplicates, keep the order
    pool = ThreadPoolExecutor(max_workers=min(8, cpu_count()))
    try:
        return dict(zip(files, pool.map(probe, files)))
    finally:
        pool.shutdown(cancel_futures=True)      # Ctrl+C: don't work through the rest of the list first


def _is_cover(s: dict) -> bool:
    return bool(s.get("disposition", {}).get("attached_pic"))


def video_stream(info: dict) -> dict | None:
    return next((s for s in info.get("streams", [])
                 if s.get("codec_type") == "video" and not _is_cover(s)), None)


def audio_stream(info: dict) -> dict | None:
    return next((s for s in info.get("streams", []) if s.get("codec_type") == "audio"), None)


def detect_type(info: dict) -> str:
    v, a = video_stream(info), audio_stream(info)
    if v is None:
        return "audio" if a else "unknown"      # mp3/m4a with cover art stays "audio"
    if a:
        return "video"
    fmt = info.get("format", {})
    frames = _int(v.get("nb_frames"))
    duration = _float(fmt.get("duration"), 0.0)
    name = fmt.get("format_name", "")
    if frames == 1 or "_pipe" in name or name == "image2" or (frames is None and duration < 0.2):
        return "image"
    return "video"                               # animated gif / silent clip → treated as video


def get_duration(info: dict) -> float:
    d = _float(info.get("format", {}).get("duration"))
    if not d:
        for s in info.get("streams", []):
            d = _float(s.get("duration"))
            if d:
                break
    if not d or d <= 0:
        raise RuntimeError("Could not read the duration of this file")
    return d


def get_fps(v: dict) -> Fraction:
    """Exact source frame rate (e.g. 30000/1001), 30 if ffprobe gives nothing sane."""
    for key in ("avg_frame_rate", "r_frame_rate"):
        try:
            n, d = str(v.get(key, "0/1")).split("/")
            fps = Fraction(int(n), int(d))
            if 0 < fps <= 240:
                return fps.limit_denominator(100000)
        except (ValueError, ZeroDivisionError):
            pass
    return Fraction(30)


def file_kind(path: Path) -> str | None:
    """video / image / audio going by the file extension, None for anything else."""
    ext = path.suffix.lower()
    return "video" if ext in VIDEO_EXTS else "image" if ext in IMAGE_EXTS else "audio" if ext in AUDIO_EXTS else None


def natural_key(p: Path) -> list:
    """Sort key that puts clip2 before clip10."""
    return [int(t) if t.isdigit() else t.lower() for t in re.split(r"(\d+)", str(p))]


def collect_media(folder: Path, skip: Path) -> dict:
    """All media files under `folder` by kind: {"video": [...], "image": [...], "audio": [...]}, only the kinds that
    were found, in natural order, ignoring our output folder."""
    skip, root = skip.resolve(), folder.resolve()
    # ratecap's own results are only ignored when scanning a folder that CONTAINS the output folder,
    # a folder inside it (for example output/youtube/My Mix) is a normal input
    ignore_output = skip != root and skip not in root.parents
    found = {"video": [], "image": [], "audio": []}
    for p in folder.rglob("*"):
        kind = file_kind(p)
        if kind and p.is_file() and not any(part.startswith(".tmp_") for part in p.parts):
            if not (ignore_output and skip in p.resolve().parents):
                found[kind].append(p)
    return {k: sorted(v, key=natural_key) for k, v in found.items() if v}


def is_interlaced(path: Path, v: dict) -> bool:
    """Camcorder footage (AVCHD .MTS) is usually interlaced, which looks combed if re-encoded as is."""
    fo = v.get("field_order", "unknown")
    if fo in ("tt", "bb", "tb", "bt"):
        return True
    if fo == "progressive":
        return False
    try:    # ffprobe doesn't always know for transport streams, so look at the first frames
        r = subprocess.run(["ffmpeg", "-hide_banner", "-nostdin", "-v", "info", "-i", str(path), "-map", "0:v:0",
                            "-vf", "idet", "-frames:v", "150", "-an", "-f", "null", NULL_DEVICE],
                           capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=60)
    except (OSError, subprocess.SubprocessError):
        return False
    # ffmpeg prints the idet stats twice (an empty warm-up block first), the last one is the real result
    found = re.findall(r"Multi frame detection:\s*TFF:\s*(\d+)\s*BFF:\s*(\d+)\s*Progressive:\s*(\d+)", r.stderr)
    if not found:
        return False
    tff, bff, prog = map(int, found[-1])
    return tff + bff > 3 * prog         # clearly interlaced, not just a few ambiguous frames


def sar_factor(v: dict) -> float:
    """Pixel aspect ratio of an anamorphic clip (1440x1080 AVCHD is 4:3), 1.0 for normal square pixels."""
    try:
        n, d = str(v.get("sample_aspect_ratio", "1:1")).split(":")
        f = int(n) / int(d)
    except (ValueError, ZeroDivisionError):
        return 1.0
    return f if f > 0 and abs(f - 1) > 0.01 else 1.0


def is_hdr(v: dict | None) -> bool:
    return bool(v) and v.get("color_transfer") in HDR_TRANSFERS


def alpha_plane(path: Path, info: dict) -> str | None:
    """Where a picture keeps its transparency: "inside" the picture or in a "separate" one (AVIF). None if it has none, also
    when it could have some but every pixel is solid, as in most screenshots."""
    streams = [s for s in info.get("streams", []) if s.get("codec_type") == "video"]
    fmt = streams[0].get("pix_fmt") or "" if streams else ""
    if path.suffix.lower() == ".avif" and len(streams) == 2 and (streams[1].get("pix_fmt") or "").startswith("gray") \
            and all(streams[0].get(k) == streams[1].get(k) for k in ("width", "height")):
        where, args = "separate", ["-map", "0:v:1", "-vf", "format=gray"]
    elif fmt == "pal8" or any(x in fmt for x in ("rgba", "bgra", "argb", "abgr", "yuva", "gbrap")) or fmt.startswith("ya"):
        where, args = "inside", ["-map", "0:v:0", "-vf", "format=rgba,alphaextract"]
    else:
        return None
    args[-1] += ",signalstats,metadata=print:key=lavfi.signalstats.YMIN:file=-"
    try:
        r = subprocess.run(["ffmpeg", "-hide_banner", "-nostdin", "-v", "error", "-i", str(path), *args,
                            "-frames:v", "1", "-f", "null", NULL_DEVICE],
                           capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=60)
    except (OSError, subprocess.SubprocessError):
        return where
    lowest = re.search(r"YMIN=(\d+)", r.stdout)
    return None if lowest and int(lowest.group(1)) == 255 else where


def range_bytes(path: Path, start: float, length: float) -> int | None:
    """How many bytes of the file belong to this stretch of it (reads the packet sizes, decodes nothing)."""
    try:
        r = subprocess.run(["ffprobe", "-v", "error", "-show_entries", "packet=size", "-of", "csv=p=0",
                            "-read_intervals", f"{start:.3f}%+{length:.3f}", str(path)],
                           capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=120)
        return sum(int(x) for x in re.findall(r"^\d+", r.stdout, re.M)) or None
    except (OSError, subprocess.SubprocessError):
        return None


def media_lines(info: dict, path: Path, kind: str) -> list:
    """Compact technical summary of a file: [(label, text)] for Video / Audio / Image / File."""
    fmt = info.get("format", {})
    size = path.stat().st_size
    dur = _float(fmt.get("duration"))
    total = _float(fmt.get("bit_rate")) or (size * 8 / dur if dur else None)
    audios = [s for s in info.get("streams", []) if s.get("codec_type") == "audio"]
    a_bps = sum(_float(a.get("bit_rate"), 0.0) for a in audios)
    rows = []
    v = video_stream(info)
    if v and kind == "image":
        rows.append(("Image", f"{v.get('codec_name', '?')}, {v.get('width')}x{v.get('height')}, {v.get('pix_fmt', '')}".rstrip(", ")))
    elif v:
        bits = [f"{v.get('codec_name', '?')}{' ' + v['profile'] if v.get('profile') else ''}",
                f"{v.get('width')}x{v.get('height')}",
                f"{float(get_fps(v)):.3f}".rstrip("0").rstrip(".") + " fps"]
        scan = {"progressive": "progressive"}.get(v.get("field_order"), "interlaced" if v.get("field_order") in ("tt", "bb", "tb", "bt") else "")
        if scan:
            bits[-1] += f" {scan}"
        if v.get("pix_fmt"):
            bits.append(v["pix_fmt"])
        if is_hdr(v):
            bits.append(HDR_TRANSFERS[v["color_transfer"]])
        vb = _float(v.get("bit_rate"))
        if vb:
            bits.append(fmt_rate(vb))
        elif total and total > a_bps:           # many containers (MPEG-TS) don't state it, so estimate from the total
            bits.append("~" + fmt_rate(total - a_bps))
        rows.append(("Video", ", ".join(bits)))
    if audios:
        a = audios[0]
        ch = _int(a.get("channels"))
        layout = {1: "mono", 2: "stereo", 6: "5.1", 8: "7.1"}.get(ch, f"{ch}ch" if ch else "")
        bits = [a.get("codec_name", "?"), layout]
        if _float(a.get("sample_rate")):
            bits.append(f"{float(a['sample_rate']) / 1000:g} kHz")
        if _float(a.get("bit_rate")):
            bits.append(fmt_rate(float(a["bit_rate"])))
        extra = f"  (+{len(audios) - 1} more)" if len(audios) > 1 else ""
        rows.append(("Audio", ", ".join(b for b in bits if b) + extra))
    names = fmt.get("format_name", "")
    box = path.suffix[1:].upper() + (" (MPEG-TS)" if "mpegts" in names else "")
    parts = [box, fmt_bytes(size)]
    if dur and kind != "image":
        parts.append(fmt_duration(dur))
    if total and kind != "image":
        parts.append(fmt_rate(total))
    rows.append(("File", ", ".join(p for p in parts if p.strip())))
    return rows
