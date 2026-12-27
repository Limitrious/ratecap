"""The trim screen: a picture, a timeline and keys to pick the part of a clip to keep."""
from __future__ import annotations

__lazy_modules__ = ["re", "shutil"]

import math
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from fractions import Fraction
from pathlib import Path
from typing import NamedTuple

from prompt_toolkit.application import Application
from prompt_toolkit.filters import Condition
from prompt_toolkit.formatted_text import fragment_list_width
from prompt_toolkit.key_binding import KeyBindings
from prompt_toolkit.keys import Keys
from prompt_toolkit.layout import FormattedTextControl, Layout, Window
from prompt_toolkit.styles import Style

from . import desktop
from .common import ACCENT, GOOD, _float, _int, fmt_duration, fmt_size, parse_time
from .compress import tonemap_filters
from .ffmpeg import has_filter
from .media import get_fps, is_hdr, sar_factor, video_stream
from .prompts import BACK

MIN_COLUMNS, MIN_ROWS = 50, 14
SETTLE_SECONDS = 0.15           # the cursor counts as standing still after this long
MAX_PREVIEWS = 200              # first quick round, only keyframes
MAX_EXACT_PREVIEWS = 1000       # second round, evenly spread
READ_ALL_BELOW = 1920 * 1080 * 30 * 600         # pixels in a clip that is still worth decoding completely for that
# Starting ffmpeg can take a second on Windows (a virus scanner reading the whole program), so it is started rarely, never
# while something waits for it, and enough frames are kept around the cursor to hold a key down through such a second.
MARGIN = 60                     # frames kept ready on both sides of the cursor
BACK_RUN = 120                  # how many are fetched at once when going back
MAX_NEAR = 300
SEEK_ABOVE = 900                # longer than this many seconds: jump through the file instead of reading all of it
CHECK_SECONDS = 2               # what [ and ] play
STYLE = Style([("title", "bold"), ("dim", "fg:#808080"), ("key", f"fg:{ACCENT} bold"), ("cursor", f"fg:{ACCENT} bold"),
               ("keep", f"fg:{GOOD}"), ("warn", "fg:#ffd75f")])


def clock(sec: float) -> str:
    """A position with hundredths, enough to tell single frames apart: 1:23.45"""
    hundredths = int(round(sec * 100))
    return f"{fmt_duration(hundredths // 100)}.{hundredths % 100:02d}"


# ──────────────────────────────────────────────────────────────────────────────
# WHAT THE TERMINAL CAN SHOW
# ──────────────────────────────────────────────────────────────────────────────

def screen_works() -> bool:
    """Whether this is a real terminal that is big enough and understands the usual control codes."""
    if not (sys.stdin and sys.stdout and sys.stdin.isatty() and sys.stdout.isatty()):
        return False
    size = shutil.get_terminal_size()
    if size.columns < MIN_COLUMNS or size.lines < MIN_ROWS:
        return False
    if os.name == "nt":
        from prompt_toolkit.output.windows10 import is_win_vt100_enabled
        return is_win_vt100_enabled()
    return os.environ.get("TERM") != "dumb"


def _ask_terminal(question: str, end: str, timeout: float = 0.5) -> str:
    """Send a control code that the terminal answers as if the answer was typed, and read up to `end`."""
    answer, stop_at = "", time.monotonic() + timeout
    if os.name == "nt":
        import msvcrt
        sys.stdout.write(question)
        sys.stdout.flush()
        while time.monotonic() < stop_at and not answer.endswith(end):
            if msvcrt.kbhit():
                answer += msvcrt.getwch()
            else:
                time.sleep(0.005)
        return answer
    import select
    import termios
    import tty
    fd = sys.stdin.fileno()
    before = termios.tcgetattr(fd)
    try:
        tty.setcbreak(fd)
        sys.stdout.write(question)
        sys.stdout.flush()
        while not answer.endswith(end) and select.select([fd], [], [], max(0, stop_at - time.monotonic()))[0]:
            got = os.read(fd, 1)
            if not got:
                break
            answer += got.decode("latin-1")
    finally:
        termios.tcsetattr(fd, termios.TCSANOW, before)
    return answer


def parse_graphics(answer: str, usual: tuple = (10, 20)) -> tuple | None:
    """The (width, height) of a character in pixels if the terminal says it can show sixel pictures, else None.
    `usual` is for terminals that don't say the size: Windows Terminal always uses 10x20 for pictures."""
    features = re.search(r"\x1b\[\?([\d;]*)c", answer)
    if not features or "4" not in features.group(1).split(";")[1:]:
        return None
    cell = re.search(r"\x1b\[6;(\d+);(\d+)t", answer)
    if cell and int(cell.group(1)) and int(cell.group(2)):
        return int(cell.group(2)), int(cell.group(1))
    return usual


def _window_cell() -> tuple:
    """The size of a character going by the window size, where the system knows that (not on Windows)."""
    try:
        import fcntl
        import struct
        import termios
        rows, cols, w, h = struct.unpack("4H", fcntl.ioctl(sys.stdout.fileno(), termios.TIOCGWINSZ, bytes(8)))
        return (w // cols, h // rows) if w >= cols > 0 and h >= rows > 0 else (10, 20)
    except (ImportError, OSError, ValueError):
        return 10, 20


def sixel_cell() -> tuple | None:
    try:
        # the second question is answered by every terminal, so there is no waiting for one that ignores the first
        answer = _ask_terminal("\x1b[16t\x1b[c", "c")
    except (OSError, ValueError, ImportError):
        return None
    return parse_graphics(answer, _window_cell())


# ──────────────────────────────────────────────────────────────────────────────
# PICTURES
# ──────────────────────────────────────────────────────────────────────────────

def display_size(v: dict) -> tuple:
    """Width and height the way a player shows it: upright phone videos turned, wide pixels stretched."""
    w, h = max(1, _int(v.get("width"), 16) * sar_factor(v)), max(1, _int(v.get("height"), 9))
    turn = next((_float(d["rotation"], 0) for d in v.get("side_data_list", []) if "rotation" in d), 0)
    return (h, w) if round(abs(turn)) % 180 == 90 else (w, h)


class Frame(NamedTuple):
    data: bytes                     # palette indexes and then the palette, or rgb24 for the half blocks
    w: int
    h: int
    zoom: int = 1                   # every pixel is shown this many times as large

    def rough(self) -> Frame:
        """Half the resolution at the same size on screen, that is drawn a lot faster."""
        data, w, h, zoom = self
        if zoom > 1:
            return self
        palette, similar, merge = data[w * h:], {}, bytearray(256)
        for i in range(256):                # colors that are nearly the same become one: fewer colors, less to draw
            merge[i] = similar.setdefault(tuple(c >> 3 for c in palette[i * 4:i * 4 + 3]), i)
        rows = b"".join([data[y * w:(y + 1) * w:2] for y in range(0, h, 2)]).translate(merge)
        return Frame(rows + palette, w // 2, h // 2, 2)


def sixel(frame: Frame) -> str:
    """A frame as sixel text: bands of 6 rows, and in each band a line of characters per color. The rows are handled as
    whole numbers, going pixel by pixel would be far too slow."""
    data, w, h, zoom = frame
    palette, dot = data[w * h:], (1 << zoom) - 1
    out = [f'\x1bP0;0;0q"1;1;{w * zoom};{h * zoom}']
    for i in sorted(set(data[:w * h])):
        b, g, r = palette[i * 4:i * 4 + 3]
        out.append(f"#{i};2;{round(r / 2.55)};{round(g / 2.55)};{round(b / 2.55)}")
    for top in range(0, h, 6 // zoom):
        rows = [data[y * w:(y + 1) * w] for y in range(top, min(top + 6 // zoom, h))]
        used = [set(row) for row in rows]
        for color in set().union(*used):
            bits = 0
            for n, row in enumerate(rows):
                if color in used[n]:
                    bits |= int.from_bytes(row.translate(_only(color, dot << n * zoom)), "big")
            line = bits.to_bytes(w, "big").rstrip(b"\0").translate(_TO_SIXEL)
            if zoom > 1:
                wide = bytearray(len(line) * zoom)
                for n in range(zoom):
                    wide[n::zoom] = line
                line = wide
            out.append(f"#{color}{_RUNS.sub(_shorten, line.decode('ascii'))}$")
        out.append("-")
    return "".join(out) + "\x1b\\"


_TO_SIXEL = bytes((i & 63) + 63 for i in range(256))
_RUNS = re.compile(r"\?{4,}|~{4,}")         # empty and full stretches, looking for others as well takes longer than it saves
_TABLES: dict = {}


def _shorten(m) -> str:
    return f"!{m.end() - m.start()}{m.group()[0]}"


def _only(color: int, bit: int) -> bytes:
    """Translation table that turns one color into `bit` and all others into 0."""
    table = _TABLES.get((color, bit))
    if table is None:
        table = _TABLES[color, bit] = bytes(bit if i == color else 0 for i in range(256))
    return table


def half_blocks(frame: Frame, row: int, col: int) -> str:
    """An rgb24 frame as text: every character is two pixels, one above the other."""
    data, w, h, _ = frame
    out = []
    for y in range(0, h - 1, 2):
        out.append(f"\x1b[{row + y // 2};{col}H")
        last = None
        for x in range(w):
            a, b = (y * w + x) * 3, ((y + 1) * w + x) * 3
            pair = data[a:a + 3] + data[b:b + 3]
            if pair != last:
                out.append("\x1b[38;2;%d;%d;%d;48;2;%d;%d;%dm" % tuple(pair))
                last = pair
            out.append("\u2580")
        out.append("\x1b[0m")
    return "".join(out)


class Pictures:
    """Fetches frames in the background: previews from all over the clip, to have something to show while the cursor moves
    far, and every single frame close to the cursor."""

    def __init__(self, path: Path, v: dict, duration: float, cell: tuple | None, changed):
        self.path, self.v, self.duration, self.cell, self.changed = path, v, duration, cell, changed
        self.fps = get_fps(v)
        self.last = int(duration * self.fps)
        self.size = None                # (width, height) on screen in pixels, set once the window size is known
        self.previews: dict = {}        # {time: frame}
        self.near: dict = {}            # {frame number: frame}, around the cursor
        self.tried: set = set()         # numbers that ffmpeg has no frame for, like after the end
        self.want: int | None = None
        self.jumped, self.direction = True, 1
        self.coming = range(0)          # the numbers that are on their way into `near`
        self.cancelled = False          # ...but the cursor went somewhere else
        self.generation = 0             # goes up when the size changes: what older threads still bring in is dropped
        self.lock = threading.Condition()
        self.procs: dict = {}           # {process: what it is for}

    def fit(self, columns: int, rows: int) -> tuple:
        """Choose the picture size for this much room and return how many (columns, rows) it covers."""
        cw, ch = self.cell or (1, 2)
        dw, dh = display_size(self.v)
        room_w, room_h = columns * cw, rows * ch
        if self.cell:
            room_w, room_h = min(room_w, 640), min(room_h, 480)
        else:
            room_w = min(room_w, 120)
        k = min(room_w / dw, room_h / dh)
        size = max(2, int(dw * k) // 2 * 2), max(2, int(dh * k) // 2 * 2)
        if size != self.size:
            self._restart(size)
        return math.ceil(size[0] / cw), math.ceil(size[1] / ch)

    def _restart(self, size: tuple) -> None:
        with self.lock:
            self.size, self.generation = size, self.generation + 1
            self.previews, self.near, self.tried, self.coming = {}, {}, set(), range(0)
            self.jumped, self.cancelled, generation = True, False, self.generation
            _kill(list(self.procs))
            self.lock.notify_all()
        for target in (self._load_near, self._load_previews):
            threading.Thread(target=target, args=(generation, size), daemon=True).start()

    def close(self) -> None:
        with self.lock:
            self.generation += 1
            _kill(list(self.procs))
            self.lock.notify_all()

    def at(self, n: int, fetch: bool = True) -> Frame | None:
        """The best picture there is right now for frame number n. With `fetch` better ones are on their way."""
        with self.lock:
            if fetch and n != self.want:
                step = n - self.want if self.want is not None else MARGIN
                self.jumped = abs(step) > 3
                self.direction = 1 if self.jumped or step > 0 else -1
                self.want = n
                if self.coming and n not in self.near and n not in self.coming:
                    self.cancelled, self.coming = True, range(0)
                    _kill([p for p, purpose in self.procs.items() if purpose == "near"])
                self.lock.notify_all()
            if n in self.near:
                return self.near[n]
            fps = float(self.fps)
            best, distance = None, math.inf
            for k, frame in self.near.items():
                if abs(k - n) / fps < distance:
                    best, distance = frame, abs(k - n) / fps
            for t, frame in self.previews.items():
                if abs(t - n / fps) < distance:
                    best, distance = frame, abs(t - n / fps)
            return best

    def _frames(self, purpose: str, generation: int, size: tuple, before: list, after: list, first: str = ""):
        """The frames ffmpeg puts out for these arguments, one after the other."""
        zoom = 2 if self.cell and purpose == "previews" else 1
        w, h = size[0] // zoom, size[1] // zoom
        filters = f"{first}scale={w}:{h}"
        if is_hdr(self.v) and has_filter("zscale") and has_filter("tonemap"):
            filters += "," + ",".join(tonemap_filters(self.v))
        if self.cell:
            filters += f",split[a][b];[a]palettegen=max_colors={64 if zoom > 1 else 128}:stats_mode=single" \
                       ":reserve_transparent=0[p];[b][p]paletteuse=new=1:dither=none"
        cmd = ["ffmpeg", "-hide_banner", "-nostdin", "-loglevel", "quiet", *before, "-i", str(self.path),
               "-map", f"0:{_int(self.v.get('index'), 0)}", "-vf", filters, *after, "-fps_mode", "passthrough",
               "-pix_fmt", "pal8" if self.cell else "rgb24", "-f", "rawvideo", "-"]
        length = w * h + 1024 if self.cell else w * h * 3
        priority = getattr(subprocess, "BELOW_NORMAL_PRIORITY_CLASS", 0) if purpose == "previews" else 0
        try:                            # not while holding the lock, because this is what can take a second
            proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                    creationflags=priority)
        except OSError:
            return
        with self.lock:
            self.procs[proc] = purpose
            if generation != self.generation or purpose == "near" and self.cancelled:
                _kill([proc])
        try:
            while True:
                data = proc.stdout.read(length)
                if len(data) < length:
                    return
                yield Frame(data, w, h, zoom)
        finally:
            _kill([proc])
            proc.stdout.close()
            proc.wait()
            with self.lock:
                del self.procs[proc]

    # ── previews ──

    def _keep_preview(self, t: float, frame: Frame, generation: int, replaces: list) -> bool:
        with self.lock:
            if generation != self.generation:
                return False
            for old in replaces:
                self.previews.pop(old, None)
            self.previews[t] = frame
            useful = self.want is None or self.want not in self.near and abs(t - self.want / self.fps) < 10
        if useful:
            self.changed()
        return True

    def _spread(self, generation: int, size: tuple, step: float, before: list) -> int:
        """Read through the clip and keep a preview every `step` seconds, in place of the older ones there. Returns how many
        different ones there were."""
        last, different = None, 0
        with self.lock:
            older = sorted(self.previews, reverse=True)
        for n, frame in enumerate(self._frames("previews", generation, size, before, [], f"fps={1 / step:.6f}:start_time=0,")):
            t = n * step
            if frame == last:
                frame = last                        # the same keyframe again: don't store it twice
            else:
                last, different = frame, different + 1
            replaces = []
            while older and older[-1] <= t:
                replaces.append(older.pop())
            if t > self.duration or not self._keep_preview(t, frame, generation, replaces):
                break
        return different

    def _load_previews(self, generation: int, size: tuple) -> None:
        keyframes = ["-skip_frame", "nokey"]
        if self.duration > SEEK_ABOVE:              # first a few from all over the file, then the gaps in between
            count = MAX_PREVIEWS // 2
            for n in sorted(range(count), key=lambda n: (-((n & -n) or count), n)):
                t = n * self.duration / count
                for frame in self._frames("previews", generation, size,
                                          [*keyframes, "-noaccurate_seek", "-ss", f"{t:.3f}"], ["-frames:v", "1"]):
                    self._keep_preview(t, frame, generation, [])
                if generation != self.generation:
                    return
            return
        found = 0
        if self.duration > 30:                      # only the keyframes is much faster, but some clips hardly have any
            found = self._spread(generation, size, max(self.duration / MAX_PREVIEWS, 0.5), keyframes)
        pixels = _int(self.v.get("width"), 1920) * _int(self.v.get("height"), 1080) * float(self.fps) * self.duration
        if generation == self.generation and (pixels < READ_ALL_BELOW or found < self.duration / 20):
            self._spread(generation, size, max(self.duration / MAX_EXACT_PREVIEWS, 0.1), [])

    # ── every frame around the cursor ──

    def _next_job(self, position: int | None) -> tuple | None:
        """What to do for the frames around the cursor: ("read", position) from an ffmpeg that is there already,
        ("ahead", first) or ("back", first, last) to start a new one. None when there are enough."""
        n = self.want
        if n is None:
            return None

        def gap(numbers) -> int | None:
            return next((k for k in numbers if 0 <= k <= self.last and k not in self.near and k not in self.tried), None)
        ahead, behind = gap(range(n, n + MARGIN)), gap(range(n, n - MARGIN, -1))
        back = ("back", max(0, behind - BACK_RUN + 1), behind) if behind is not None else None
        if ahead is None or back and self.direction < 0:
            return back
        if position is not None and position <= ahead < position + MARGIN:
            return "read", position
        return "ahead", max(0, n - 15) if ahead == n else ahead

    def _load_near(self, generation: int, size: tuple) -> None:
        stream = position = None                    # an ffmpeg that waits to be read further, and which frame comes next
        while True:
            with self.lock:
                self.lock.wait_for(lambda: generation != self.generation or self._next_job(position))
                n = self.want
                job = self._next_job(position) if generation == self.generation else None
                if job and job[0] != "read" and self.jumped and self.lock.wait_for(
                        lambda: generation != self.generation or self.want != n, SETTLE_SECONDS):
                    continue                        # still jumping around
                if generation != self.generation:
                    break
                self.cancelled = False
                self.coming = range(job[1], job[2] + 1 if job[0] == "back" else job[1] + 2 * MARGIN)
            if job[0] == "back":
                k = job[1]
                run = self._run(generation, size, k, job[2] + 1 - k)
                for frame in run:
                    if not self._keep_near(k, frame, generation):
                        break
                    k += 1
                run.close()
                self._finished(k, job[2] + 1, generation)
                continue
            if job[0] == "ahead":
                if stream:
                    stream.close()
                stream, position = self._run(generation, size, job[1]), job[1]
            frame = next(stream, None)
            if frame and self._keep_near(position, frame, generation):
                position += 1
            else:
                self._finished(position, self.last + 1, generation)
                stream.close()
                stream = position = None
        if stream:
            stream.close()

    def _run(self, generation: int, size: tuple, first: int, count: int | None = None):
        return self._frames("near", generation, size, ["-ss", f"{float(first / self.fps):.6f}"],
                            ["-frames:v", str(count)] if count else [], f"fps={self.fps}:start_time=0,")

    def _keep_near(self, k: int, frame: Frame, generation: int) -> bool:
        with self.lock:
            if generation != self.generation or self.cancelled:
                return False
            self.near[k] = frame
            if len(self.near) > MAX_NEAR:
                del self.near[max(self.near, key=lambda x: abs(x - self.want))]
            wanted = k == self.want
        if wanted:
            self.changed()
        return True

    def _finished(self, first: int, end: int, generation: int) -> None:
        """ffmpeg has stopped at `first`. If that was before `end` and not our doing, there are no more: don't ask again."""
        with self.lock:
            if generation == self.generation:
                if not self.cancelled:
                    self.tried.update(range(first, end))
                self.coming = range(0)


def _kill(procs: list) -> None:
    for p in procs:
        try:
            p.kill()
        except OSError:
            pass


# ──────────────────────────────────────────────────────────────────────────────
# PLAYING
# ──────────────────────────────────────────────────────────────────────────────

class Player:
    """Plays a part of the clip over and over in an ffplay window, and says where it is."""

    def __init__(self, path: Path, info: dict, v: dict | None, moved):
        self.path, self.v, self.moved = path, v, moved
        self.offset = _float(info.get("format", {}).get("start_time"), 0.0)      # camcorder clips don't start at 0
        self.proc = None
        self.playing = self.failed = False
        self.turn = 0                   # goes up with every play and stop
        self.lock = threading.Lock()

    def command(self, start: float, end: float) -> list:
        # ffplay can only jump to a keyframe, often seconds too early. The filters throw away what comes before the start.
        first = max(0.0, start + self.offset - 0.001)
        cmd = ["ffplay", "-hide_banner", "-loglevel", "error", "-stats", "-ss", f"{start:.6f}", "-t", f"{end - start:.6f}",
               "-loop", "0", "-af", f"atrim=start={first:.6f}", "-window_title", f"ratecap: {clock(start)} to {clock(end)}"]
        if self.v is None:
            cmd += ["-vn", "-showmode", "waves", "-x", "640", "-y", "200"]
        else:
            w, h = display_size(self.v)
            k = min(1.0, 854 / w, 600 / h)
            w, h = int(w * k), int(h * k)
            cmd += ["-vf", f"select='gte(t,{first:.6f})'", "-x", str(w), "-y", str(h)]
            spot = desktop.beside_active_window(w)
            if spot:
                cmd += ["-left", str(spot[0]), "-top", str(spot[1])]
        return [*cmd, "-alwaysontop", "-sn", str(self.path)]

    def play(self, start: float, end: float) -> None:
        self.stop()
        self.playing, self.failed = True, False
        # in the background, because starting ffplay can take a second as well
        threading.Thread(target=self._run, args=(self.command(start, end), self.turn, start, end), daemon=True).start()

    def _run(self, cmd: list, turn: int, start: float, end: float) -> None:
        """ffplay keeps printing its position: "  12.34 A-V: 0.001 ..." """
        try:
            proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        except OSError:
            proc = None
        with self.lock:
            if turn == self.turn:
                self.proc = proc
            elif proc:
                _kill([proc])               # stopped while it was starting
        shown = 0.0
        while proc:
            data = proc.stderr.read1(4096)
            if not data:
                proc.stderr.close()
                proc.wait()
                break
            found = re.findall(rb"(\d+\.\d+)\s+(?:A-V|M-V|M-A)", data)
            if found and time.monotonic() - shown > 0.1 and turn == self.turn:
                shown = time.monotonic()
                self.moved(min(max(float(found[-1]) - self.offset, start), end))
        with self.lock:
            if turn == self.turn:
                self.playing, self.failed = False, proc is None or proc.returncode != 0
        self.moved(None)

    def stop(self) -> None:
        with self.lock:
            self.turn, self.playing = self.turn + 1, False
            proc, self.proc = self.proc, None
        if proc is not None:
            _kill([proc])


class Painter:
    """Turns frames into text for the terminal in the background. That can take longer than a held-down key needs to
    repeat, so frames that are outdated before it gets to them are skipped and the timeline never waits for the picture."""

    def __init__(self, show):
        self.show = show                    # called with (text, what was asked for)
        self.job = self.done = None
        self.lock = threading.Condition()
        threading.Thread(target=self._work, daemon=True).start()

    def paint(self, job) -> None:
        """job: (frame, whether the rough version is enough, (row, column), window size), None for nothing or "stop"."""
        with self.lock:
            self.job = job
            self.lock.notify_all()

    def _work(self) -> None:
        while True:
            with self.lock:
                self.lock.wait_for(lambda: self.job is not self.done)
                job = self.done = self.job
            if job == "stop":
                return
            if job is None:
                continue
            frame, rough, (row, col), _ = job
            if len(frame.data) == frame.w * frame.h * 3:
                text = half_blocks(frame, row, col)
            else:
                text = f"\x1b[{row};{col}H{sixel(frame.rough() if rough else frame)}"
            self.show(text, job)


# ──────────────────────────────────────────────────────────────────────────────
# THE SCREEN
# ──────────────────────────────────────────────────────────────────────────────

class TrimScreen:
    def __init__(self, path: Path, info: dict, duration: float, current: tuple | None, target: int,
                 cell: tuple | None = None, **app_args):
        self.path, self.duration, self.target = path, duration, target
        self.v = video_stream(info)
        self.fps = float(get_fps(self.v)) if self.v else 10.0           # sound moves in steps of 0.1 s
        self.start, self.end = (current[0], current[0] + current[1]) if current else (0.0, duration)
        self.cursor = self.start
        self.typed = ""                 # a time being typed
        self.file_size = path.stat().st_size
        self.asked = None               # the picture that is on screen or being drawn, see Painter.paint
        self.moved_at, self.timer = 0.0, None
        self.place = None               # (row, column) of the picture, from 1
        self.has_player = shutil.which("ffplay") is not None
        self.app = Application(layout=Layout(Window(FormattedTextControl(self._text, show_cursor=False))),
                               key_bindings=self._keys(), style=STYLE, full_screen=True, after_render=self._draw, **app_args)
        self.app.ttimeoutlen = 0.05     # Esc reacts right away
        self.pictures = Pictures(path, self.v, duration, cell, self.app.invalidate) if self.v else None
        self.painter = Painter(self._show)
        self.player = Player(path, info, self.v, self._player_moved)

    def run(self):
        """(start, end) in seconds, or BACK."""
        try:
            return self.app.run()
        finally:
            self.player.stop()
            self.painter.paint("stop")
            if self.pictures:
                self.pictures.close()

    # ── moving ──

    @property
    def last(self) -> float:
        """The last position there is something to see at."""
        return max(0.0, self._snap(self.duration - 1 / self.fps))

    def _snap(self, t: float) -> float:
        return round(t * self.fps) / self.fps

    def move_to(self, t: float) -> None:
        self.player.stop()
        self.cursor, self.moved_at = min(max(0.0, self._snap(t)), self.last), time.monotonic()

    def _player_moved(self, t: float | None) -> None:
        if t is not None and self.player.playing:
            self.cursor, self.moved_at = min(self._snap(t), self.last), time.monotonic()
        self.app.invalidate()

    def set_start(self) -> None:
        self.start = self.cursor
        if self.end <= self.start:
            self.end = self.duration

    def set_end(self) -> None:
        """The frame on screen is the last one that is kept."""
        self.end = self.duration if self.cursor >= self.last else self.cursor + 1 / self.fps
        if self.start >= self.end:
            self.start = 0.0

    def play(self, start: float, end: float) -> None:
        if self.has_player:
            self.player.play(start, end)

    # ── keys ──

    def _keys(self) -> KeyBindings:
        keys = KeyBindings()
        typing = Condition(lambda: bool(self.typed))

        def on(*names, **more):
            def add(action):
                for name in names:
                    keys.add(name, eager=True, **more)(lambda event: action())
            return add

        def step(seconds: float):
            return lambda: self.move_to(self.cursor + seconds)

        on(Keys.Left)(step(-1))
        on(Keys.Right)(step(1))
        on(Keys.ShiftLeft, Keys.PageDown)(step(-10))
        on(Keys.ShiftRight, Keys.PageUp)(step(10))
        on(",", "<")(step(-1 / self.fps))
        on(".", ">", filter=~typing)(step(1 / self.fps))
        on(Keys.Home)(lambda: self.move_to(0))
        on(Keys.End)(lambda: self.move_to(self.duration))
        on("i", "I")(self.set_start)
        on("o", "O")(self.set_end)

        @on("p", "P", " ")
        def _play():
            if self.player.playing:
                self.player.stop()
            else:
                self.play(self.start, self.end)

        on("[")(lambda: self.play(self.start, min(self.end, self.start + CHECK_SECONDS)))
        on("]")(lambda: self.play(max(self.start, self.end - CHECK_SECONDS), self.end))

        def type_(char: str):
            def add():
                self.typed = (self.typed + char)[:12]
            return add

        for digit in "0123456789":
            on(digit)(type_(digit))
        on(":", filter=typing)(type_(":"))
        on(".", filter=typing)(type_("."))

        @on(Keys.Backspace, filter=typing)
        def _erase():
            self.typed = self.typed[:-1]

        @on(Keys.Enter)
        def _enter():
            if self.typed:
                t, self.typed = parse_time(self.typed), ""
                if t is not None:
                    self.move_to(t)
            else:
                self.app.exit(result=(self.start, self.end))

        @on(Keys.Escape)
        def _escape():
            if self.typed:
                self.typed = ""
            else:
                self.app.exit(result=BACK)

        on(Keys.ControlC, Keys.ControlQ)(lambda: self.app.exit(exception=KeyboardInterrupt))
        keys.add(Keys.Any)(lambda event: None)
        return keys

    # ── what it looks like ──

    def key_help(self) -> list:
        """(key, what it does) for everything that works right now."""
        if self.typed:
            return [("Enter", "go there"), ("Esc", "cancel")]
        moves = [("\u2190/\u2192", "1 second"), ("Shift+\u2190/\u2192", "10 seconds"),
                 (", .", "one frame" if self.v else "0.1 seconds"), ("0-9", "type a time to go to")]
        play = [("P", "stop" if self.player.playing else "play this part with sound"), ("[", "play the first 2 s"),
                ("]", "play the last 2 s")] if self.has_player else []
        return [*moves, ("I", "start here"), ("O", "end here"), *play, ("Enter", "done"), ("Esc", "back")]

    def _help_lines(self, width: int) -> list:
        lines, line = [], []
        for key, text in self.key_help():
            item = [("class:key", key), ("", f" {text}")]
            if line and fragment_list_width(line) + 3 + fragment_list_width(item) > width - 1:
                lines.append(line)
                line = []
            line += [("", "   " if line else " "), *item]
        return [*lines, line]

    def _timeline(self, width: int) -> list:
        left, right = " 0:00 ", f" {fmt_duration(self.duration)}"
        n = max(10, width - len(left) - len(right) - 1)

        def at(t: float) -> int:
            return min(n - 1, max(0, int(t / self.duration * n)))
        a, b, cursor = at(self.start), max(at(self.start), at(self.end - 1e-6)), at(self.cursor)
        out = [("class:dim", left)]
        for i in range(n):
            if i == cursor:
                out.append(("class:cursor", "\u25bc"))
            elif a <= i <= b:
                out.append(("class:keep", "[" if i == a else "]" if i == b else "\u2588"))
            else:
                out.append(("class:dim", "\u2500"))
        return [*out, ("class:dim", right)]

    def size_hint(self) -> str:
        """What this part means for the target size."""
        length, target = self.end - self.start, fmt_size(self.target)
        if self.file_size * length / self.duration <= self.target:
            return f"This part already fits in {target}"
        return f"At {target}: about {self.target * 8 / 1000 / length * 0.97:,.0f} kbps"

    def _status(self) -> list:
        if self.typed:
            return [("class:cursor", f" Go to: {self.typed}_")]
        if not self.has_player:
            return [("class:dim", " To play the part here, install the full FFmpeg build (it comes with ffplay)")]
        if self.player.failed:
            return [("class:warn", " ffplay couldn't play this file")]
        if self.player.playing:
            return [("class:keep", " Playing"), ("class:dim", "   In the player window: "), ("class:key", "Space"),
                    ("class:dim", " pause   "), ("class:key", "Q"), ("class:dim", " close")]
        return [("class:dim", f" {self.size_hint()}")]

    def _text(self) -> list:
        size = self.app.output.get_size()
        width, help_lines = size.columns, self._help_lines(size.columns)
        name = [("class:title", f" Trim \u00b7 {self.path.name}"), ("class:dim", f" \u00b7 {fmt_duration(self.duration)}"
                + (f" \u00b7 {self.fps:.4g} fps" if self.v else ""))]
        below = [[], self._timeline(width), [],
                 [("class:cursor", f" \u25bc {clock(self.cursor)}"), ("", f"    Start {clock(self.start)}   End {clock(self.end)}   "),
                  ("class:keep", f"Keeping {clock(self.end - self.start)}")], self._status(), [], *help_lines]
        picture = []
        room = size.rows - 2 - len(below)
        self.place = None
        if self.pictures and room >= 4:
            cols, rows = self.pictures.fit(width - 2, room)
            left = max(0, (width - cols) // 2)
            self.place = (3, left + 1)
            picture = [[] for _ in range(rows)]
            if self._picture() is None:
                picture[rows // 2] = [("class:dim", "Loading the picture...".center(width - 1))]
        out = []
        for line in [name, [], *picture, *below]:
            out += [*line, ("", "\n")]
        return out[:-1]

    def _picture(self) -> Frame | None:
        return self.pictures.at(round(self.cursor * self.fps), fetch=not self.player.playing)

    def _draw(self, app) -> None:
        """Have the picture drawn into the lines that were left empty for it. prompt_toolkit only rewrites text that
        changed, so it stays until the next one."""
        frame = self._picture() if self.place else None
        if frame is None or app.is_done:
            self.asked = None
            self.painter.paint(None)
            return
        still = time.monotonic() - self.moved_at
        rough = still < SETTLE_SECONDS
        if rough:                           # come back for the sharp one
            if self.timer:
                self.timer.cancel()
            self.timer = app.loop.call_later(SETTLE_SECONDS - still + 0.01, app.invalidate)
        job = (frame, rough, self.place, app.output.get_size())
        if self.asked and self.asked[0] is frame and self.asked[2:] == job[2:] and self.asked[1] <= rough:
            return                          # it's there already, as sharp or sharper
        self.asked = job
        self.painter.paint(job)

    def _show(self, text: str, job: tuple) -> None:
        """Called by the painter's thread, but only the main one may write to the terminal."""
        shown = threading.Event()

        def show() -> None:
            if self.place == job[2] and self.app.output.get_size() == job[3] and not self.app.is_done:
                self.app.output.write_raw(f"\x1b7{text}\x1b8")
                self.app.output.flush()
            shown.set()
        try:
            self.app.loop.call_soon_threadsafe(show)
        except (AttributeError, RuntimeError):      # the screen was closed
            return
        shown.wait(1)


def trim_screen(path: Path, info: dict, duration: float, current: tuple | None, target: int):
    """Pick a part on the timeline: (start, end), or BACK to leave it as it was."""
    return TrimScreen(path, info, duration, current, target, sixel_cell() if video_stream(info) else None).run()
