"""Sony Handycam (AVCHD) footage: read the recording date from the clip and burn it into the picture.

A Handycam stores the recording time twice inside every .MTS clip:
  1. as a picture-subtitle track (the exact "Data Code" graphic the camera shows)
  2. as MDPM metadata in the H.264 stream (a real date and time every ~0.5 s)
The CPI/MPL files next to the clip are not needed for the date.
"""
from __future__ import annotations

__lazy_modules__ = ["questionary", "shutil", "tempfile"]

import calendar
import math
import os
import shutil
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

import questionary
from rich.markup import escape

from .common import _float, _int, console, save_config, unique_path
from .convert import creation_meta, plan_audio
from .ffmpeg import run_ffmpeg
from .media import get_duration, is_interlaced, sar_factor, video_stream
from .progress import UI
from .prompts import BACK, ask, kv, qconfirm, qselect, qselect_back, qtext

MTS_EXTS = {".mts", ".m2ts"}
MDPM_UUID = bytes.fromhex("17ee8c60f84d11d98cd60800200c9a66")
# Handycam on-screen Data Code, measured from a capture of the camera's own playback (fractions of the frame):
# two right-aligned lines (date over time), medium-weight white digits with a thin black outline, no background box.
# The camera spaces its characters differently from a normal font, so each group (day, month, year, hours,
# minutes, seconds) is placed on its own at the position measured from that capture.
DC_SIZE = 0.0702        # font size / frame height (Arial Regular digits are 0.716 of this)
DC_RIGHT = 0.917        # right edge of the digits / frame width
DC_DATE_TOP = 0.7009    # top of the date digits / frame height
DC_TIME_TOP = 0.7824    # top of the time digits / frame height
DC_BEARING = 0.05       # a glyph's right side bearing in font sizes (turns an ink edge into a text origin)
DC_DASH_DROP = 0.0298   # a lone hyphen is placed by its own top edge, so it is dropped to where the camera draws it
# right ink edge of each group, as a fraction of the frame height, counted left from the right edge of the text
DC_X_DATE = {"year": 0.0, "dash2": -0.1616, "month": -0.1871, "dash1": -0.2700, "day": -0.2962}
DC_X_TIME = {"sec": 0.0, "min": -0.0928, "hour": -0.1885}
BURN_QUALITY = [("High quality (looks identical to the original, recommended)", 18),
                ("Very high quality (bigger files)", 14),
                ("Lossless (huge files, some players can't open them)", 0)]
BURN_SPEEDS = [("Fast", "veryfast"), ("Balanced", "medium"), ("Slow (smaller file)", "slow")]


def find_avchd_stream(path: Path) -> Path | None:
    """The STREAM folder of an AVCHD recording (a card or a copy of it), or None."""
    cands = [path / rel for rel in ("PRIVATE/AVCHD/BDMV/STREAM", "AVCHD/BDMV/STREAM", "BDMV/STREAM", "STREAM")]
    if path.name.upper() == "STREAM":
        cands.append(path)
    for d in cands:
        try:
            if d.is_dir() and any(p.suffix.lower() in MTS_EXTS for p in d.iterdir()):
                return d
        except OSError:
            pass
    return None


def _bcd(b: int) -> int:
    return (b >> 4) * 10 + (b & 15)


def parse_mdpm(data: bytes):
    """Decode Sony's MDPM block (what follows the SEI UUID). Returns (datetime, camera model) or None."""
    if data[:4] != b"MDPM":
        return None
    tags = {}
    for k in range(data[4] if len(data) > 4 else 0):
        e = data[5 + 5 * k: 10 + 5 * k]
        if len(e) < 5:
            break
        tags[e[0]] = e[1:]
    t18, t19 = tags.get(0x18), tags.get(0x19)      # 0x18 = zone/year/month, 0x19 = day/hour/minute/second (BCD)
    if not t18 or not t19:
        return None
    try:
        dt = datetime(_bcd(t18[1]) * 100 + _bcd(t18[2]), _bcd(t18[3]), _bcd(t19[0]),
                      _bcd(t19[1]), _bcd(t19[2]), _bcd(t19[3]))
    except ValueError:
        return None
    model = b"".join(tags.get(t, b"") for t in (0xE4, 0xE5, 0xE6)).rstrip(b"\0").decode("ascii", "replace")
    return dt, model


def _pes_pts(b: bytes) -> int:
    return (((b[0] >> 1) & 7) << 30) | (b[1] << 22) | ((b[2] >> 1) << 15) | (b[3] << 7) | (b[4] >> 1)


def _picture_starts(f, pid: int, want: int = 1024):
    """(pts, first `want` or so bytes) of every timestamped picture in one PID of a transport stream (188 and 192
    byte packets). Only the packets at the start of a picture are looked at one by one, the rest is skipped."""
    head = f.read(400)
    f.seek(0)
    size = 192 if head[4:5] == b"G" and head[196:197] == b"G" else 188
    skip = size - 188
    # second header byte -> 1 if that packet starts a picture and the high PID bits match
    is_start = bytes((b & 0x5F) == (0x40 | pid >> 8) for b in range(256))
    pts, buf = None, bytearray()                # pts is None while there is no picture to collect
    while True:
        chunk = f.read(size * 2048)
        n = len(chunk) // size
        if not n:
            break
        starts = chunk[skip + 1:n * size:size].translate(is_start)
        k = -1
        while True:
            k = k + 1 if pts is not None else starts.find(1, k + 1)
            if k < 0 or k >= n:
                break
            p = chunk[k * size + skip:(k + 1) * size]
            if p[0] != 0x47 or (((p[1] & 0x1F) << 8) | p[2]) != pid or not p[3] & 0x10:
                continue
            payload = p[(5 + p[4]) if p[3] & 0x20 else 4:]
            if p[1] & 0x40:
                if pts is not None:
                    yield pts, buf
                pts, buf = None, bytearray()
                if payload[:3] != b"\x00\x00\x01" or len(payload) < 15 or not payload[7] & 0x80:
                    continue
                pts = _pes_pts(payload[9:14])
                payload = payload[9 + payload[8]:]
            buf += payload
            if len(buf) >= want:
                yield pts, buf
                pts = None
    if pts is not None:
        yield pts, buf


def read_mdpm(path: Path, pid: int, start_time: float, max_hits: int = 12) -> tuple:
    """First few MDPM stamps as ([(seconds from the start of the file, datetime)], camera model)."""
    samples, model = [], None
    with open(path, "rb") as f:
        for pts, buf in _picture_starts(f, pid):        # the stamp sits in the first bytes of each picture
            i = buf.find(MDPM_UUID)
            r = parse_mdpm(bytes(buf[i + 16:i + 16 + 200])) if i >= 0 else None
            if r:
                samples.append((pts / 90000 - start_time, r[0]))
                model = model or r[1]
                if len(samples) >= max_hits:
                    break
    return samples, model


def inspect_clip(path: Path, info: dict) -> dict:
    """The recording date of a clip, read from the Sony MDPM stamps inside its video stream."""
    out = {"first": None, "offset": None, "model": None,
           "duration": _float(info.get("format", {}).get("duration"), 0.0)}
    v = video_stream(info)
    try:
        pid = int(str(v.get("id")), 0) if v else None
    except ValueError:
        pid = None
    if not pid or "mpegts" not in info.get("format", {}).get("format_name", ""):
        return out
    try:
        samples, out["model"] = read_mdpm(path, pid, _float(info["format"].get("start_time"), 0.0))
    except OSError:
        return out
    if samples:
        out["first"] = samples[0][1]
        # each stamp says "the clock showed S during this frame", so the clock's phase must fit all of them
        pairs = [(p, calendar.timegm(dt.timetuple())) for p, dt in samples]
        lo = max(s - p for p, s in pairs)
        hi = min(s + 1 - p for p, s in pairs)
        out["offset"] = (lo + hi) / 2 if lo < hi else lo
    return out


def find_font() -> Path | None:
    if os.name == "nt":
        base = Path(os.environ.get("WINDIR", "C:/Windows")) / "Fonts"
        names = ["arial.ttf", "segoeui.ttf", "tahoma.ttf", "verdana.ttf", "arialbd.ttf"]
        bases = [base]
    else:
        names = ["LiberationSans-Regular.ttf", "Arial.ttf", "Arial Unicode.ttf", "DejaVuSans.ttf", "Helvetica.ttc"]
        bases = [Path(p) for p in ("/usr/share/fonts/truetype/dejavu", "/usr/share/fonts/TTF",
                                   "/usr/share/fonts/truetype/liberation", "/Library/Fonts",
                                   "/System/Library/Fonts/Supplemental", "/System/Library/Fonts")]
    for n in names:             # the preferred font wins, whichever folder it is in
        for b in bases:
            if (b / n).is_file():
                return b / n
    return None


def date_segments(offset: float, duration: float) -> list:
    """The calendar date for each stretch of the clip, split where midnight passes: [(from s, to s or None, date)]."""
    t, out = 0.0, []
    while True:
        wall = datetime.fromtimestamp(offset + t, timezone.utc)
        midnight = (wall.replace(hour=0, minute=0, second=0, microsecond=0) + timedelta(days=1)).timestamp() - offset
        if midnight > duration + 1:
            out.append((t, None, wall))
            return out
        out.append((t, midnight, wall))
        t = midnight


def datecode_filters(burn: dict, w: int, h: int) -> list:
    """Draw the Handycam Data Code: date over time, right aligned, white digits with a thin black outline.
    The drawtext filters read font.ttf from ffmpeg's working folder."""
    size = max(12, round(h * DC_SIZE))
    emb = max(0, round(h / 1080))       # a white border of this width thickens the regular font to the camera's weight
    outl = max(2, round(h / 720))       # width of the black outline (thin, like the camera)

    def piece(text: str, x_off: float, top: float, extra: str = "") -> tuple:
        x = f"x='w*{DC_RIGHT}+{x_off * h + DC_BEARING * size:.2f}-text_w'"
        base = f"drawtext=fontfile=font.ttf:fontsize={size}:text='{text}':{x}:y='h*{top}'{extra}"
        if emb:
            return (f"{base}:fontcolor=black:borderw={emb + outl}:bordercolor=black",
                    f"{base}:fontcolor=white:borderw={emb}:bordercolor=white")
        return (None, f"{base}:fontcolor=white:borderw={outl}:bordercolor=black")

    def lay(pieces: list) -> list:      # all outlines first, so a neighbour's outline never covers a digit
        return [f for f, _ in pieces if f] + [f for _, f in pieces]

    segs = date_segments(burn["offset"], burn["duration"])
    date = []
    for a, b, wall in segs:
        when = "" if len(segs) == 1 else f":enable='gte(t,{a:.3f})*lt(t,{b if b is not None else 1e9:.3f})'"
        date += [piece(f"{wall.year}", DC_X_DATE["year"], DC_DATE_TOP, when),
                 piece("-", DC_X_DATE["dash2"], DC_DATE_TOP + DC_DASH_DROP, when),
                 piece(f"{wall.month}", DC_X_DATE["month"], DC_DATE_TOP, when),
                 piece("-", DC_X_DATE["dash1"], DC_DATE_TOP + DC_DASH_DROP, when),
                 piece(f"{wall.day}", DC_X_DATE["day"], DC_DATE_TOP, when)]
    whole = math.floor(burn["offset"])
    frac = burn["offset"] - whole

    def clock(fmt: str) -> str:         # the running time from the clip's own timestamps
        return "%{pts\\:gmtime\\:" + str(whole) + "\\:" + fmt + "}"

    time_ = lay([piece(clock("%H"), DC_X_TIME["hour"], DC_TIME_TOP),
                 piece("\\:" + clock("%M"), DC_X_TIME["min"], DC_TIME_TOP),      # a literal colon needs \: even in quotes
                 piece("\\:" + clock("%S"), DC_X_TIME["sec"], DC_TIME_TOP)])
    if frac > 0.001:        # line the clock's second boundaries up with the camera's, then undo the shift
        time_ = [f"setpts=PTS+{frac:.4f}/TB", *time_, f"setpts=PTS-{frac:.4f}/TB"]
    return [*lay(date), *time_]


def video_graph_args(pre: list, burn: dict | None, post: list, w: int, h: int) -> list:
    """ffmpeg arguments that pick the video stream, run the filters and burn the date in."""
    chain = list(pre)
    if burn:
        chain += datecode_filters(burn, w, h)
    chain += post
    return ["-map", "0:v:0", *(["-vf", ",".join(chain)] if chain else [])]


def scan_clips(files: list, infos: dict) -> dict:
    return {f: inspect_clip(f, infos[f]) for f in files}


def ask_burn(clips: dict) -> bool:
    """Offer to burn the recording date into the video, and say clearly what was or wasn't found."""
    dated = [c["first"] for c in clips.values() if c["first"]]
    if dated:
        a, b = min(dated), max(dated)
        model = next((c["model"] for c in clips.values() if c["model"]), "")
        span = f"{a:%d-%m-%Y %H:%M:%S}" if a == b else f"{a:%d-%m-%Y %H:%M} to {b:%d-%m-%Y %H:%M}"
        kv("Recorded", f"{span}   {escape(model)}")
    else:
        console.print("[yellow]No recording date was found in the video of these files.[/yellow]")
    if find_font() is None:
        console.print("[yellow]No usable font was found on this computer, the date can't be drawn.[/yellow]")
        return False
    return ask(qconfirm("Burn the recording date and time into the video (Handycam style)?", default=bool(dated)))


def plan_burn(files: list, clips: dict) -> dict:
    """Burn settings per clip. Clips with no usable date are never given a made-up one silently."""
    font = find_font()
    out, missing = {}, []
    for f in files:
        c = clips[f]
        if c["offset"] is not None:
            out[f] = {"offset": c["offset"], "font": font, "duration": c["duration"]}
        else:
            missing.append(f)
    if missing:
        names = ", ".join(m.name for m in missing[:5]) + ("..." if len(missing) > 5 else "")
        console.print(f"[yellow]{len(missing)} clip(s) contain no recording date: {escape(names)}[/yellow]")
        options = [questionary.Choice("Use the file's modified date (it is when the recording ENDED, may be off)", "mtime"),
                   questionary.Choice("Skip these clips", "skip")]
        if len(missing) == 1:
            options.insert(1, questionary.Choice("Type the start date and time myself", "manual"))
        how = ask(qselect("What should be used for them?", choices=options))
        for f in missing:
            if how == "skip":
                out[f] = None
                continue
            if how == "manual":
                s = ask(qtext("Start date and time (YYYY-MM-DD HH:MM:SS)",
                              validate=lambda t: _valid_stamp(t) or "Use the format 2026-06-19 17:01:32"))
                offset = calendar.timegm(datetime.strptime(s.strip(), "%Y-%m-%d %H:%M:%S").timetuple())
            else:
                end = datetime.fromtimestamp(f.stat().st_mtime)
                offset = calendar.timegm(end.timetuple()) - clips[f]["duration"]
            out[f] = {"offset": offset, "font": font, "duration": clips[f]["duration"]}
    return out


def _valid_stamp(t: str) -> bool:
    try:
        datetime.strptime(t.strip(), "%Y-%m-%d %H:%M:%S")
        return True
    except ValueError:
        return False


def ask_burn_quality(config: dict) -> dict:
    """Quality, encode speed and audio handling for the high-quality burn-in. Any question can go back."""
    STAGES = ["crf", "preset", "audio"]
    ans: dict = {}
    i = 0
    while 0 <= i < len(STAGES):
        stage = STAGES[i]
        back_ok = i > 0

        if stage == "crf":
            val = qselect_back("Quality", BURN_QUALITY, back_ok=back_ok,
                               default=ans.get("crf", config.get("burn_crf", 18)))
            if val is BACK:
                i -= 1; continue
            ans["crf"] = val

        elif stage == "preset":
            val = qselect_back("Encoding speed", BURN_SPEEDS, back_ok=back_ok,
                               default=ans.get("preset", config.get("burn_preset", "medium")))
            if val is BACK:
                i -= 1; continue
            ans["preset"] = val

        else:  # audio
            val = qselect_back("Audio", [
                questionary.Choice("Keep original audio", "keep"),
                questionary.Choice("Convert to AAC 256 kbps (plays on more devices)", "aac")],
                back_ok=back_ok, default=ans.get("audio", config.get("convert_audio", "keep")))
            if val is BACK:
                i -= 1; continue
            ans["audio"] = val

        i += 1

    config.update({"burn_crf": ans["crf"], "burn_preset": ans["preset"], "convert_audio": ans["audio"]})
    save_config(config)
    return {"crf": ans["crf"], "preset": ans["preset"], "audio": ans["audio"]}


def burn_quality(inp: Path, dst_dir: Path, stem: str, info: dict, burn: dict, crf: int, preset: str,
                 audio_mode: str, ui: UI, threads: int | None = None) -> Path:
    """Re-encode to H.264 MP4 with the date burned in, keeping resolution, frame rate and all audio."""
    v = video_stream(info)
    if v is None:
        raise RuntimeError("No video stream in this file")
    duration = get_duration(info)
    w, h = _int(v.get("width"), 1920), _int(v.get("height"), 1080)
    acodecs = [s.get("codec_name", "") for s in info.get("streams", []) if s.get("codec_type") == "audio"]
    a_args, _, bad = plan_audio(acodecs, "mp4", audio_mode)
    if bad:
        ui.note(f"[yellow]  {escape(bad)} audio can't go into MP4, converting the audio to AAC 256 kbps[/yellow]")
        a_args, _, _ = plan_audio(acodecs, "mp4", "aac")

    pre = []
    if is_interlaced(inp, v):
        pre.append("bwdif=mode=send_frame:parity=auto:deint=interlaced")     # keeps the frame rate (29.97i -> 29.97p)
        ui.tag("deinterlaced")
    f = sar_factor(v)
    if f != 1.0:                # anamorphic clips (for example 1440x1080) need square pixels for the text to look right
        w = max(2, round(w * f / 2) * 2)
        pre.append(f"scale={w}:{h},setsar=1")
    st = inp.stat()
    with tempfile.TemporaryDirectory(dir=dst_dir, prefix=".tmp_burn_") as td:
        td = Path(td)
        shutil.copy(burn["font"], td / "font.ttf")
        out_try = td / "out.mp4"
        ui.stage("encoding")
        run_ffmpeg(["-i", str(inp), *video_graph_args(pre, burn, [], w, h), "-map", "0:a?", "-dn",
                    "-c:v", "libx264", "-crf", str(crf), "-preset", preset, "-pix_fmt", "yuv420p",
                    *(["-threads", str(threads)] if threads else []),
                    *a_args, "-movflags", "+faststart", *creation_meta(info, st), out_try],
                   ui, duration, cwd=td)
        dst = unique_path(dst_dir, stem, ".mp4")
        os.replace(out_try, dst)
    os.utime(dst, (st.st_atime, st.st_mtime))
    return dst
