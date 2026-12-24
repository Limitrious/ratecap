"""Running ffmpeg: live progress, real error messages, cancelling, and which GPU encoders work."""
from __future__ import annotations

__lazy_modules__ = ["shutil", "tempfile"]

import functools
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from typing import TYPE_CHECKING

from .common import Cancelled, FFmpegError, _float, console

if TYPE_CHECKING:
    from .progress import Lane

NULL_DEVICE = "NUL" if os.name == "nt" else "/dev/null"

def check_ffmpeg() -> None:
    if shutil.which("ffmpeg") is None or shutil.which("ffprobe") is None:
        console.print("[bold red]FFmpeg / ffprobe not found in PATH[/bold red]")
        console.print("Download full build → https://www.gyan.dev/ffmpeg/builds/")
        sys.exit(1)


# ── GPU encoders ─────────────────────────────────────────────────────────────
GPU_VENDORS = {"nvenc": "NVIDIA (NVENC)", "amf": "AMD (AMF)", "qsv": "Intel (Quick Sync)"}


@functools.lru_cache(maxsize=None)
def encoder_works(name: str) -> bool:
    """`ffmpeg -encoders` lists GPU encoders even on computers without that GPU, so actually try it."""
    fmt = "yuv420p" if name.endswith("nvenc") else "nv12"
    try:
        r = subprocess.run(
            ["ffmpeg", "-hide_banner", "-nostdin", "-loglevel", "error",
             "-f", "lavfi", "-i", "color=black:s=640x480:d=0.2",
             "-c:v", name, "-pix_fmt", fmt, "-f", "null", "-"],
            capture_output=True, timeout=30,
        )
        return r.returncode == 0
    except (OSError, subprocess.SubprocessError):
        return False


def gpu_encoders(base: str | None) -> list:
    """The GPU vendors (keys of GPU_VENDORS) that can really encode `base` (h264 / hevc / av1) on this computer."""
    if not base:
        return []
    with ThreadPoolExecutor(max_workers=len(GPU_VENDORS)) as pool:
        works = list(pool.map(lambda v: encoder_works(f"{base}_{v}"), GPU_VENDORS))
    return [v for v, ok in zip(GPU_VENDORS, works) if ok]


@functools.lru_cache(maxsize=None)
def has_filter(name: str) -> bool:
    """Whether this ffmpeg build includes a filter (zscale is missing from some)."""
    r = subprocess.run(["ffmpeg", "-hide_banner", "-filters"], capture_output=True, text=True,
                       encoding="utf-8", errors="replace")
    return any(line.split()[1:2] == [name] for line in r.stdout.splitlines())


# With parallel jobs, several ffmpeg processes can be in flight from different threads at once, so Ctrl+C
# cannot rely on a single local `proc` the way one-job-at-a-time code could: the main thread's
# KeyboardInterrupt only unwinds its own stack. kill_active() lets it reach every running ffmpeg immediately.
_ACTIVE_PROCS: set = set()
_ACTIVE_LOCK = threading.Lock()
_CANCELLED = threading.Event()      # once set, no new ffmpeg may start (a killed 2-pass job would retry otherwise)


def kill_active() -> None:
    _CANCELLED.set()
    with _ACTIVE_LOCK:
        procs = list(_ACTIVE_PROCS)
    for p in procs:
        try:
            if p.poll() is None:
                p.kill()
        except OSError:
            pass


STALL_SECONDS = 90


def _watch(proc, err, last: list, finished: threading.Event) -> None:
    """ffmpeg can freeze after an encoder error instead of exiting. Stop it when it has reported an error and then
    shown no sign of life for a while, so one file can't hang a whole batch."""
    while not finished.wait(5):
        if time.monotonic() - last[0] > STALL_SECONDS and os.fstat(err.fileno()).st_size:
            proc.kill()
            return


def run_ffmpeg(args: list, ui: "Lane | None" = None, duration: float | None = None, cwd=None) -> None:
    cmd = ["ffmpeg", "-hide_banner", "-nostdin", "-y", "-loglevel", "error",
           "-nostats", "-progress", "pipe:1", *map(str, args)]
    if _CANCELLED.is_set():
        raise Cancelled("Cancelled")
    with tempfile.TemporaryFile("w+", encoding="utf-8", errors="replace") as err:
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=err, cwd=cwd,
                                text=True, encoding="utf-8", errors="replace")
        last, finished = [time.monotonic()], threading.Event()
        with _ACTIVE_LOCK:
            _ACTIVE_PROCS.add(proc)
        try:
            if _CANCELLED.is_set():          # cancelled while this one was starting, kill_active() missed it
                proc.kill()
            threading.Thread(target=_watch, args=(proc, err, last, finished), daemon=True).start()
            for line in proc.stdout:
                last[0] = time.monotonic()
                if ui and duration and line.startswith("out_time_us="):
                    us = _float(line.split("=", 1)[1])
                    if us is not None:
                        ui.tick(us / 1e6 / duration)
            rc = proc.wait()
        finally:
            finished.set()
            if proc.poll() is None:          # Ctrl+C etc. → don't leave ffmpeg running
                proc.kill()
                proc.wait()
            with _ACTIVE_LOCK:
                _ACTIVE_PROCS.discard(proc)
        if rc != 0:
            if _CANCELLED.is_set():
                raise Cancelled("Cancelled")
            err.seek(0)
            raise FFmpegError(err.read().strip()[-800:] or f"ffmpeg exited with code {rc}")
