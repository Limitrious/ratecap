"""Shared basics: the console, settings file, errors and small helpers."""
from __future__ import annotations

__lazy_modules__ = ["json", "re"]

import json
import os
import re
import threading
from pathlib import Path

from rich.console import Console
from rich.theme import Theme

ACCENT, GOOD = "#00d7ff", "#5fd75f"        # the same two colors in the menus and in everything printed
# highlight=False: rich would otherwise color every number, path and quoted word it finds, also inside file names
console = Console(highlight=False, emoji=False, theme=Theme({
    "accent": ACCENT, "accent.bold": f"bold {ACCENT}", "accent.dim": f"dim {ACCENT}",
    "bar.complete": ACCENT, "bar.finished": GOOD, "bar.pulse": ACCENT, "progress.percentage": ACCENT,
    "progress.elapsed": "dim", "progress.remaining": "dim", "progress.spinner": ACCENT, "status.spinner": ACCENT,
}))

BASE_DIR = Path(__file__).resolve().parent.parent       # where main.py is
CONFIG_FILE = BASE_DIR / "config.json"
LEGACY_CONFIG_FILE = BASE_DIR / "compressor_config.json"        # read once if config.json is missing
DEFAULT_OUTPUT_FOLDER = BASE_DIR / "output"

MIB = 1_048_576


class FFmpegError(RuntimeError):
    pass


class Cancelled(RuntimeError):
    pass


def _float(x, default=None):
    try:
        return float(x)
    except (TypeError, ValueError):
        return default


def _int(x, default=None):
    try:
        return int(x)
    except (TypeError, ValueError):
        return default


_PATH_LOCK = threading.Lock()


def unique_path(folder: Path, stem: str, ext: str) -> Path:
    """A free path under `folder`. Reserves it immediately (empty file) so two concurrent jobs never collide,
    even on the same stem; every caller replaces this placeholder with the real file right after."""
    with _PATH_LOCK:
        p = folder / f"{stem}{ext}"
        n = 1
        while p.exists():
            p = folder / f"{stem}_{n}{ext}"
            n += 1
        p.touch()
    return p


def load_config() -> dict:
    for path in (CONFIG_FILE, LEGACY_CONFIG_FILE):
        try:
            with open(path, "r", encoding="utf-8") as f:
                data = json.load(f)
            return data if isinstance(data, dict) else {}
        except (OSError, ValueError):
            continue
    return {}


def save_config(data: dict) -> None:
    try:
        with open(CONFIG_FILE, "w", encoding="utf-8") as f:
            json.dump(data, f, indent=2)
    except OSError:
        console.print("[yellow]Warning: could not save config[/yellow]")


def to_path(text: str) -> Path:
    """Absolute path for something typed or dragged in (ffmpeg runs in another folder, so relative ones would break)."""
    return Path(os.path.abspath(os.path.expanduser(text)))


def fmt_secs(sec: float) -> str:
    sec = int(round(sec))
    h, rem = divmod(sec, 3600)
    m, s = divmod(rem, 60)
    return f"{h}h {m:02d}m" if h else f"{m}m {s:02d}s" if m else f"{s}s"


def fmt_bytes(n: float) -> str:
    return f"{n / 1_073_741_824:.2f} GiB" if n >= 1_073_741_824 else f"{n / 1_048_576:.2f} MiB"


def fmt_duration(sec) -> str:
    sec = int(sec or 0)
    h, rem = divmod(sec, 3600)
    m, s = divmod(rem, 60)
    return f"{h}:{m:02d}:{s:02d}" if h else f"{m}:{s:02d}"


def fmt_rate(bps: float) -> str:
    return f"{bps / 1e6:.1f} Mb/s" if bps >= 1e6 else f"{bps / 1e3:.0f} kb/s"


def cpu_count() -> int:
    return os.cpu_count() or 4


def ffmpeg_threads(workers: int) -> int:
    """Threads for ONE ffmpeg when `workers` of them run at once, so together they don't oversubscribe the CPU."""
    return max(1, cpu_count() // max(1, workers))


_UNITS = {"": MIB, "b": 1, "k": 1000, "kb": 1000, "kib": 1024, "m": 1_000_000, "mb": 1_000_000, "mib": MIB,
          "g": 1_000_000_000, "gb": 1_000_000_000, "gib": 1024 * MIB}


def parse_size(text: str) -> int | None:
    """Bytes for a typed size: "500 KB", "1.5", "25mb", "0.5 GiB". A bare number is MiB. None if it isn't a size.
    KB/MB/GB are the decimal units, the smaller reading, so the file also fits a limit that meant KiB/MiB/GiB."""
    m = re.fullmatch(r"\s*(\d+(?:[.,]\d+)?|[.,]\d+)\s*([a-z]*)\s*", text.lower())
    if not m or m.group(2) not in _UNITS:
        return None
    n = int(float(m.group(1).replace(",", ".")) * _UNITS[m.group(2)])
    return n if n >= 1000 else None


def fmt_size(n: int) -> str:
    """A target size the way a person would write it: 25 MiB, 1.5 MiB, 500 KB."""
    if n % 1_000_000 == 0 and n % MIB:
        return f"{n // 1_000_000} MB"
    if n >= MIB:
        return f"{n / MIB:.2f}".rstrip("0").rstrip(".") + " MiB"
    return f"{n / 1000:.1f}".rstrip("0").rstrip(".") + " KB"


def parse_time(text: str) -> float | None:
    """Seconds for a typed position: "83", "1:23", "1:02:03.5". None if it isn't one."""
    parts = text.strip().replace(",", ".").split(":")
    if not 1 <= len(parts) <= 3 or not all(re.fullmatch(r"\d+", p) for p in parts[:-1]) \
            or not re.fullmatch(r"\d+(\.\d*)?|\.\d+", parts[-1]):
        return None
    sec = 0.0
    for p in parts:
        sec = sec * 60 + float(p)
    return sec


def fmt_time(sec: float) -> str:
    """A position in a file, with a decimal only when there is one: 1:23 or 1:23.5."""
    tenths = int(round(sec * 10))
    s = fmt_duration(tenths // 10)
    return f"{s}.{tenths % 10}" if tenths % 10 else s
