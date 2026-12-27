"""The compress settings: asking for them, remembering the last ones, presets, and trimming."""
from __future__ import annotations

__lazy_modules__ = ["questionary"]

from fractions import Fraction

import questionary
from rich.markup import escape

from .common import MIB, _float, console, fmt_size, fmt_time, parse_size, parse_time, save_config
from .compress import COMPRESSION_LEVELS, SOUND_MODES, allowed_formats, format_named
from .ffmpeg import GPU_VENDORS, gpu_encoders
from .prompts import BACK, kv, qselect_back, qtext_back
from .trim import screen_works, trim_screen

# frame rate choices: "original" keeps the source, "auto" lets ratecap decide, otherwise an exact rate
FPS_CHOICES = [
    ("Keep original", "original"),
    ("Adaptive (ratecap picks based on the target size)", "auto"),
    ("60 fps", Fraction(60)),
    ("59.94 fps (NTSC)", Fraction(60000, 1001)),
    ("50 fps (PAL)", Fraction(50)),
    ("30 fps", Fraction(30)),
    ("29.97 fps (NTSC)", Fraction(30000, 1001)),
    ("25 fps (PAL)", Fraction(25)),
    ("24 fps (film)", Fraction(24)),
    ("23.976 fps (NTSC film)", Fraction(24000, 1001)),
]

# "auto" shrinks only as far as the target size needs, a number is the short side
RESOLUTION_CHOICES = [
    ("Automatic (ratecap picks based on the target size)", "auto"),
    ("Keep original", "original"),
    ("2160p (4K)", 2160),
    ("1440p", 1440),
    ("1080p", 1080),
    ("720p", 720),
    ("480p", 480),
    ("360p", 360),
]

SOUND_CHOICES = [
    ("Keep as it is", "keep"),
    ("Even out the volume (quiet parts louder, loud parts softer)", "even"),
    ("Mute (no sound)", "mute"),
]

SIZE_CHOICES = {
    "image": [("200 KB", 200_000), ("500 KB   ← good for web pages", 500_000), ("1 MiB", MIB), ("2 MiB", 2 * MIB),
              ("5 MiB", 5 * MIB), ("10 MiB", 10 * MIB)],
    "other": [("1 MiB", MIB), ("8 MiB", 8 * MIB), ("10 MiB   ← most popular for short clips", 10 * MIB),
              ("20 MiB", 20 * MIB), ("25 MiB", 25 * MIB), ("50 MiB   ← good balance", 50 * MIB),
              ("100 MiB  ← high quality longer content", 100 * MIB), ("500 MiB", 500 * MIB)],
}


def _preset(name: str, kind: str, target: int, fmt: str, level: str = "normal") -> dict:
    return {"name": name, "kind": kind, "target": target, "format": fmt, "level": level, "encoder": "cpu",
            "two_pass": True, "resolution": "auto", "fps": "original", "saturation": 100.0, "sound": "keep"}


BUILTIN_PRESETS = [
    _preset("Quick share", "video", 10 * MIB, "MP4", "fast"),
    _preset("Balanced", "video", 25 * MIB, "MP4"),
    _preset("High quality", "video", 100 * MIB, "MP4"),
    _preset("Space saver", "video", 25 * MIB, "AV1 MKV"),
    _preset("Quick share", "audio", 8 * MIB, "M4A"),
    _preset("High quality", "audio", 25 * MIB, "M4A"),
    _preset("Web page", "image", 500_000, "WebP"),
    _preset("Quick share", "image", MIB, "PNG/JPEG"),
]


# ──────────────────────────────────────────────────────────────────────────────
# SETTINGS AS PLAIN DATA (config.json: the last ones used per kind of input, and saved presets)
# ──────────────────────────────────────────────────────────────────────────────

def opts_to_saved(o: dict) -> dict:
    return {"target": o["target"], "format": o["fmt"]["name"], "level": o["level"], "encoder": o["encoder"],
            "two_pass": o["two_pass"], "resolution": o["resolution"], "fps": str(o["fps"]), "saturation": o["saturation"],
            "sound": o["sound"]}


def parse_resolution(text) -> object:
    """"auto", "original" or the short side in pixels ("720p", "720", "4k"). None if it isn't one of those."""
    text = str(text).strip().lower()
    if text in ("auto", "original"):
        return text
    text = {"4k": "2160", "2k": "1440"}.get(text, text[:-1] if text.endswith("p") else text)
    return int(text) if text.isascii() and text.isdigit() and 144 <= int(text) <= 4320 else None


def parse_fps(text) -> object:
    """"original", "auto" or an exact rate ("30", "29.97", "30000/1001"). None if it isn't one of those."""
    text = str(text).strip().lower()
    if text in ("original", "auto"):
        return text
    for _, rate in FPS_CHOICES[2:]:                 # 29.97 means 30000/1001
        if text == str(rate) or _float(text) is not None and abs(float(text) - float(rate)) < 0.006:
            return rate
    try:
        rate = Fraction(text).limit_denominator(1001)
    except (ValueError, ZeroDivisionError):
        return None
    return rate if 1 <= rate <= 240 else None


def saved_to_opts(s, kind: str, has_audio: bool = True) -> dict | None:
    """Compress options from saved ones, or None when they don't suit this kind of input (or config.json was edited
    into something that makes no sense)."""
    if not isinstance(s, dict):
        return None
    fmt, fps, sat = format_named(s.get("format")), parse_fps(s.get("fps", "original")), _float(s.get("saturation"), 100.0)
    target, resolution, sound = s.get("target"), parse_resolution(s.get("resolution", "auto")), s.get("sound", "keep")
    if fmt is None or fmt not in allowed_formats(kind, has_audio) or fps is None or not 0 <= sat <= 200 \
            or not isinstance(target, int) or isinstance(target, bool) or target < 1000 \
            or s.get("level") not in COMPRESSION_LEVELS or resolution is None or sound not in SOUND_MODES:
        return None
    encoder = s.get("encoder")
    return {"target": target, "fmt": fmt, "level": s["level"], "two_pass": bool(s.get("two_pass", True)),
            "encoder": encoder if encoder in GPU_VENDORS and fmt.get("gpu") else "cpu", "resolution": resolution, "fps": fps,
            "saturation": sat, "sound": "keep" if sound == "mute" and fmt["kind"] != "video" else sound}


def check_encoder(o: dict) -> dict:
    """The same options, moved to the CPU if they ask for a GPU this computer doesn't have."""
    if o["encoder"] != "cpu" and o["encoder"] not in gpu_encoders(o["fmt"].get("gpu")):
        console.print(f"[yellow]{GPU_VENDORS[o['encoder']]} can't encode {o['fmt']['name']} on this computer, "
                      "using the CPU[/yellow]")
        return {**o, "encoder": "cpu"}
    return o


def remember(config: dict, kind: str, o: dict) -> None:
    last = config.get("last")
    config["last"] = {**(last if isinstance(last, dict) else {}), kind: opts_to_saved(o)}
    save_config(config)


def last_opts(config: dict, kind: str, has_audio: bool = True) -> dict | None:
    last = config.get("last")
    return saved_to_opts(last.get(kind), kind, has_audio) if isinstance(last, dict) else None


def user_presets(config: dict) -> list:
    saved = config.get("presets")
    return [p for p in saved if isinstance(p, dict) and isinstance(p.get("name"), str)
            and isinstance(p.get("kind"), str)] if isinstance(saved, list) else []


def save_preset(config: dict, name: str, kind: str, o: dict) -> None:
    """Add a preset. One with the same name for the same kind of input is replaced."""
    keep = [p for p in user_presets(config) if (p["name"].lower(), p["kind"]) != (name.lower(), kind)]
    config["presets"] = [*keep, {"name": name, "kind": kind, **opts_to_saved(o)}]
    save_config(config)


def presets_for(config: dict, kind: str, has_audio: bool = True) -> list:
    """(name, options) of the presets that suit this input, the user's own first. One of theirs hides a built-in one
    of the same name."""
    out, seen = [], set()
    for p in [*user_presets(config), *BUILTIN_PRESETS]:
        o = saved_to_opts(p, kind, has_audio) if p["kind"] == kind else None
        if o and p["name"].lower() not in seen:
            seen.add(p["name"].lower())
            out.append((p["name"], o))
    return out


def describe(o: dict) -> str:
    """25 MiB, MP4, normal, 2-pass, saturation 130%"""
    bits = [fmt_size(o["target"]), o["fmt"]["name"], o["level"]]
    if o["fmt"]["kind"] == "video":
        if o["encoder"] != "cpu":
            bits.append(GPU_VENDORS[o["encoder"]])
        elif o["two_pass"]:
            bits.append("2-pass")
        if o["resolution"] != "auto":
            bits.append("original resolution" if o["resolution"] == "original" else f"{o['resolution']}p")
        if o["fps"] == "auto":
            bits.append("adaptive fps")
        elif o["fps"] != "original":
            bits.append(f"{float(o['fps']):.5g} fps")
    if o["fmt"]["kind"] != "audio" and o["saturation"] != 100:
        bits.append(f"saturation {o['saturation']:g}%")
    if o["fmt"]["kind"] != "image" and o["sound"] != "keep":
        bits.append("muted" if o["sound"] == "mute" else "even volume")
    return ", ".join(bits)


# ──────────────────────────────────────────────────────────────────────────────
# TRIMMING
# ──────────────────────────────────────────────────────────────────────────────

def make_trim(start: float, end: float, duration: float) -> tuple | None:
    """(start, length) in seconds, or None if that is no usable part of the file."""
    end = min(end, duration)
    return (start, end - start) if 0 <= start and end - start >= 0.1 else None


def trim_text(trim: tuple) -> str:
    return f"{fmt_time(trim[0])} to {fmt_time(trim[0] + trim[1])}  ({fmt_time(trim[1])} long)"


def ask_trim(duration: float, current: tuple | None, clip: tuple | None = None, target: int = 25 * MIB) -> tuple | None:
    """Start and end of the part to keep: on the trim screen for a file on this computer (`clip` is its path and info),
    typed otherwise. Going back returns what was set before."""
    if clip and screen_works():
        part = trim_screen(*clip, duration, current, target)
        if part is BACK:
            return current
        trim = make_trim(*part, duration)
        if trim == (0.0, duration):
            return None
        if trim:
            kv("Trim", trim_text(trim))
            return trim
        console.print("[yellow]That part is too short, keep at least 0.1 seconds[/yellow]")
        return current
    total = fmt_time(duration)
    while True:
        a = qtext_back(f"Start at, like 0:15  (length {total})", default="0:00",
                       validate=lambda t: not t.strip() or parse_time(t) is not None or "Type a time like 1:23 or 83.5")
        if a is BACK:
            return current
        b = qtext_back("End at  (Enter = the end)", default=total,
                       validate=lambda t: not t.strip() or parse_time(t) is not None or "Type a time like 1:23 or 83.5")
        if b is BACK:
            continue
        start = parse_time(a)
        end = duration if b == total else parse_time(b)
        trim = make_trim(start, end, duration)
        if trim is None:
            console.print("[yellow]The end has to come after the start, and the start before the end of the file[/yellow]")
            continue
        if trim == (0.0, duration):
            return None
        kv("Trim", trim_text(trim))
        return trim


# ──────────────────────────────────────────────────────────────────────────────
# THE QUESTIONS
# ──────────────────────────────────────────────────────────────────────────────

def ask_settings(kind: str, has_audio: bool, config: dict, can_back: bool = False, duration: float | None = None,
                 clip: tuple | None = None, trim: tuple | None = None):
    """The one menu most jobs need: last settings, a preset, or answer everything. With `duration` (a single video or
    audio file) it also offers trimming, on a timeline if `clip` has its
    (path, info). `trim` is what was picked before. Returns (options, trim) or BACK."""
    while True:
        last = last_opts(config, kind, has_audio)
        choices = [questionary.Choice(f"Same as last time  •  {describe(last)}", "last")] if last else []
        presets = presets_for(config, kind, has_audio)
        width = max((len(n) for n, _ in presets), default=0)
        choices += [questionary.Choice(f"{n:<{width}}  •  {describe(o)}", ("preset", i))
                    for i, (n, o) in enumerate(presets)]
        choices.append(questionary.Choice("Choose the settings myself", "custom"))
        if duration:
            choices.append(questionary.Choice(
                f"Trim: {trim_text(trim)}  •  change" if trim else "Trim it first (keep only a part)", "trim"))
        if user_presets(config):
            choices.append(questionary.Choice("Delete a saved preset", "delete"))
        val = qselect_back("Settings", choices, back_ok=can_back)
        if val is BACK:
            return BACK
        if val == "trim":
            trim = ask_trim(duration, trim, clip, last["target"] if last else 25 * MIB)
            continue
        if val == "delete":
            mine = user_presets(config)
            gone = qselect_back("Delete which preset?", [(f"{p['name']}  ({p['kind']})", i) for i, p in enumerate(mine)])
            if gone is not BACK:
                config["presets"] = [p for i, p in enumerate(mine) if i != gone]
                save_config(config)
            continue
        if val == "custom":
            o = ask_options(kind, has_audio, config)
            if o is BACK:
                continue
        else:
            o = check_encoder(last if val == "last" else presets[val[1]][1])
        remember(config, kind, o)
        return o, trim


def ask_options(kind: str, has_audio: bool, config: dict) -> dict:
    """Target size, format, level and (for video/image) encoder/resolution/frame-rate/saturation/sound questions, starting from the
    settings used last time. Any question can go back to the previous one (type b, or pick << Back) instead of
    restarting. Going back out of the very first one returns BACK."""
    sizes = SIZE_CHOICES["image" if kind == "image" else "other"]
    YES_NO = [("Yes", True), ("No", False)]
    STAGES = ["size", "format", "level", "encoder", "two_pass", "resolution", "fps", "saturation", "sound"]
    ans: dict = last_opts(config, kind, has_audio) or {}
    i, direction = 0, 1
    while i < len(STAGES):
        if i < 0:
            return BACK
        stage = STAGES[i]
        video = stage in ("encoder", "two_pass", "resolution", "fps") and ans["fmt"]["kind"] == "video"

        if stage == "size":
            custom = "Custom...  (500 KB, 1.5 MiB, ...)"
            val = qselect_back("Target size", [*sizes, (custom, "custom")], default=ans.get("target"))
            if val is BACK:
                direction = -1; i -= 1; continue
            if val == "custom":
                raw = qtext_back("Custom size, like 500 KB or 1.5 (MiB when there is no unit)",
                                 validate=lambda t: parse_size(t) is not None or "Type a size like 500 KB, 1.5 or 25 MB")
                if raw is BACK:
                    continue                      # re-show the size menu, not a stage further back
                val = parse_size(raw)
            ans["target"] = val

        elif stage == "format":
            fmts = allowed_formats(kind, has_audio)
            val = qselect_back("Output format",
                               [questionary.Choice(f"{f['name']}  •  {f['group']}", f) for f in fmts],
                               default=ans.get("fmt"))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["fmt"] = val

        elif stage == "level":
            val = qselect_back("Compression level (speed ↔ quality)", COMPRESSION_LEVELS, default=ans.get("level"))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["level"] = val

        elif stage == "encoder":
            gpus = []
            if video and ans["fmt"].get("gpu"):
                with console.status("[accent.bold]Checking for GPU encoders..."):
                    gpus = gpu_encoders(ans["fmt"]["gpu"])
            if not gpus:
                ans["encoder"] = "cpu"
                i += direction; continue
            val = qselect_back("Encode with", [("CPU  -  best quality for the size", "cpu"),
                                               *[(f"GPU: {GPU_VENDORS[g]}  -  much faster, single pass", g) for g in gpus]],
                               default=ans.get("encoder", "nvenc" if config.get("gpu") else "cpu"))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["encoder"] = val

        elif stage == "two_pass":
            if not video or ans["encoder"] != "cpu":
                ans.setdefault("two_pass", True)
                i += direction; continue
            val = qselect_back("2-pass encoding? (slower, more accurate size)", YES_NO,
                               default=ans.get("two_pass", bool(config.get("two_pass", True))))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["two_pass"] = val

        elif stage == "resolution":
            if not video:
                ans["resolution"] = "auto"
                i += direction; continue
            val = qselect_back("Resolution (never made larger than the source)", RESOLUTION_CHOICES,
                               default=ans.get("resolution"))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["resolution"] = val

        elif stage == "fps":
            if not video:
                ans["fps"] = "original"
                i += direction; continue
            val = qselect_back("Frame rate", FPS_CHOICES, default=ans.get("fps"))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["fps"] = val

        elif stage == "saturation":
            if ans["fmt"]["kind"] == "audio":
                ans["saturation"] = 100.0
                i += direction; continue
            raw = qtext_back("Saturation multiplier (%)", default=f"{ans.get('saturation', 100):g}")
            if raw is BACK:
                direction = -1; i -= 1; continue
            val = _float(raw.strip().rstrip("%"))
            if val is None or val != val:
                console.print("[yellow]Invalid value → using 100%[/yellow]")
                val = 100.0
            ans["saturation"] = max(0.0, min(200.0, val))

        else:  # sound
            if ans["fmt"]["kind"] == "image" or not has_audio:
                ans["sound"] = "keep"
                i += direction; continue
            val = qselect_back("Sound", [c for c in SOUND_CHOICES if c[1] != "mute" or ans["fmt"]["kind"] == "video"],
                               default=ans.get("sound"))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["sound"] = val

        direction = 1
        i += 1

    return {k: ans[k] for k in ("target", "fmt", "level", "encoder", "two_pass", "resolution", "fps", "saturation", "sound")}


def ask_save_preset(config: dict, kind: str, o: dict) -> None:
    name = qtext_back("Name for this preset", validate=lambda t: 0 < len(t.strip()) <= 40 or "Type a name (up to 40 characters)")
    if name is BACK:
        return
    save_preset(config, name.strip(), kind, o)
    kv("Preset", f"{escape(name.strip())}  [green]saved[/]  [dim]({escape(describe(o))})[/]")
