"""The trim screen: pictures, keys and playing."""
import os
import re
import shutil
import subprocess
import time

import pytest
from conftest import ff
from prompt_toolkit.data_structures import Size
from prompt_toolkit.input import create_pipe_input
from prompt_toolkit.output import DummyOutput

from ratecap import media, options, trim
from ratecap.common import MIB
from ratecap.desktop import spot_beside
from ratecap.ffmpeg import kill_program, start_program
from ratecap.prompts import BACK

LEFT, RIGHT, SHIFT_RIGHT, END, ENTER, ESC = "\x1b[D", "\x1b[C", "\x1b[1;2C", "\x1b[F", "\r", "\x1b"


class Screen(DummyOutput):
    def __init__(self, columns=100, rows=30):
        self.size, self.raw = Size(rows=rows, columns=columns), []

    def get_size(self):
        return self.size

    def write_raw(self, data):
        self.raw.append(data)


def wait_until(check, seconds=20):
    stop_at = time.monotonic() + seconds
    while not check():
        assert time.monotonic() < stop_at, "took too long"
        time.sleep(0.01)


@pytest.fixture
def press(clips):
    """Open a file on the trim screen, press keys and return what comes out."""
    def go(keys, name="big.mp4", current=None):
        info = media.get_media_info(clips / name)
        with create_pipe_input() as pipe:
            pipe.send_text(keys)
            return trim.TrimScreen(clips / name, info, media.get_duration(info), current, MIB, input=pipe, output=Screen()).run()
    return go


@pytest.mark.parametrize("keys, start, end", [
    (ENTER, 0, 4), (RIGHT + "i" + RIGHT + "o" + ENTER, 1, 2 + 1 / 30), ("i" + SHIFT_RIGHT + "o" + ENTER, 0, 4),
    ("..." + "I" + ENTER, 0.1, 4), ("1.5" + ENTER + "i0:03" + ENTER + "," + "o" + ENTER, 1.5, 3),
    ("3" + ENTER + "i1" + ENTER + "o" + ENTER, 0, 1 + 1 / 30),          # an end before the start
    ("1" + ENTER + "o2" + ENTER + "i" + ENTER, 2, 4),                   # a start after the end
    (END + LEFT + "i" + ENTER, 3 - 1 / 30, 4), ("9:99:99:9" + ENTER + ENTER, 0, 4)])
def test_keys(press, keys, start, end):
    assert press(keys) == (pytest.approx(start), pytest.approx(end, abs=0.04))


def test_back_and_cancel(press):
    assert press(ESC) is BACK
    assert press("i" + ENTER, current=(1.0, 2.0)) == (1.0, 3.0)
    with pytest.raises(KeyboardInterrupt):
        press("\x03")


def test_sound_files_have_no_picture(press):
    assert press("5" + ENTER + "i." + "o" + ENTER, "song.mp3") == (pytest.approx(5), pytest.approx(5.2))


def test_every_key_is_on_the_screen(clips, monkeypatch):
    info = media.get_media_info(clips / "big.mp4")
    screen = trim.TrimScreen(clips / "big.mp4", info, 4.0, None, MIB, output=Screen(60, 24))
    screen.has_player = True
    text = "".join(t for _, t in screen._text())
    screen.pictures.close()
    for key in ("\u2190/\u2192", "Shift+", ", .", "0-9", "I start", "O end", "P play", "[ play", "] play", "Enter done", "Esc back"):
        assert key in text
    lines = text.split("\n")
    assert len(lines) <= 24 and max(map(len, lines)) <= 60


def test_ask_trim_uses_the_screen(clips, monkeypatch):
    monkeypatch.setattr(options, "screen_works", lambda: True)
    clip = (clips / "big.mp4", {})
    for part, trimmed in (((1.0, 3.0), (1.0, 2.0)), ((0.0, 4.0), None), (BACK, (2.0, 1.0)), ((1.0, 1.03), (2.0, 1.0))):
        monkeypatch.setattr(options, "trim_screen", lambda *a, part=part: part)
        assert options.ask_trim(4.0, (2.0, 1.0), clip) == trimmed


def test_the_first_frame_is_the_one_on_screen(clips, run, make_opts):
    """A start picked with the frame keys must not be off by one because of rounding."""
    for n in (1, 2, 7, 20):
        for how in ({"opts": make_opts(MIB)}, {"action": "trim"}):
            (made,), _ = run([clips / "big.mp4"], trim=(n / 30, 1.0), **how)
            assert _closest_frame(_gray(clips / "big.mp4"), _gray(made, "-frames:v", "1")) == n


def _gray(path, *args):
    return subprocess.run(["ffmpeg", "-v", "error", "-i", path, "-vf", "scale=64:36,format=gray", *args, "-f", "rawvideo", "-"],
                          capture_output=True, check=True).stdout


def _closest_frame(frames, first):
    size = len(first)
    return min(range(len(frames) // size), key=lambda i: sum(abs(a - b) for a, b in zip(frames[i * size:(i + 1) * size], first)))


# ── pictures ──

def test_what_the_terminal_answers():
    assert trim.parse_graphics("\x1b[?61;4;6;22c") == (10, 20)
    assert trim.parse_graphics("\x1b[6;18;9t\x1b[?62;4c") == (9, 18)
    assert trim.parse_graphics("\x1b[?1;0c") is None and trim.parse_graphics("\x1b[?4;6c") is None and trim.parse_graphics("") is None


def _read_sixel(text, w, h):
    """A small sixel reader: {(x, y): (r, g, b) in percent}."""
    body = re.fullmatch(r'\x1bP0;0;0q"1;1;(\d+);(\d+)(.*)\x1b\\', text, re.S)
    assert (int(body[1]), int(body[2])) == (w, h)
    colors, pixels, color, x, y = {}, {}, None, 0, 0
    for n, rgb, count, char, move in re.findall(r"#(\d+)((?:;\d+){4})?|(?:!(\d+))?([?-~])|([$-])", body[3]):
        if n:
            color = int(n)
            if rgb:
                colors[color] = tuple(map(int, rgb.split(";")[2:]))
        elif move:
            x, y = 0, y + 6 * (move == "-")
        else:
            for _ in range(int(count or 1)):
                pixels.update({(x, y + bit): colors[color] for bit in range(6) if (ord(char) - 63) >> bit & 1})
                x += 1
    return pixels


@pytest.mark.parametrize("zoom", [1, 2])
def test_sixel(zoom):
    w, h = 9, 8
    index = bytes((x * y + x // 5) % 5 for y in range(h) for x in range(w))
    palette = b"".join(bytes((i * 51, 255 - i * 51, i * 25, 255)) for i in range(5)).ljust(1024, b"\0")
    pixels = _read_sixel(trim.sixel(trim.Frame(index + palette, w, h, zoom)), w * zoom, h * zoom)
    assert len(pixels) == w * h * zoom * zoom
    assert all(pixels[x, y] == (round(i * 25 / 2.55), round((255 - i * 51) / 2.55), round(i * 51 / 2.55))
               for y in range(h * zoom) for x in range(w * zoom) for i in [index[y // zoom * w + x // zoom]])


def test_half_blocks():
    text = trim.half_blocks(trim.Frame(bytes(range(48)), 4, 4), 3, 5)
    assert text.count("\u2580") == 8 and "\x1b[3;5H" in text and "\x1b[4;5H" in text
    assert "38;2;0;1;2;48;2;12;13;14m" in text


@pytest.mark.parametrize("cell", [None, (10, 20)])
@pytest.mark.parametrize("name, wide", [("big.mp4", True), ("phone.mp4", False), ("hdr.mp4", True), ("camcorder.mts", True)])
def test_pictures(clips, tmp_path, name, wide, cell):
    path = clips / name
    if name == "camcorder.mts":
        path = tmp_path / name
        ff("-i", clips / "big.mp4", "-c:v", "libx264", "-preset", "ultrafast", "-g", "15", "-f", "mpegts", path)
    info = media.get_media_info(path)
    pictures = trim.Pictures(path, media.video_stream(info), media.get_duration(info), cell, lambda: None)
    try:
        cols, rows = pictures.fit(60, 20)
        w, h = pictures.size
        assert (w > h) == wide and cols <= 60 and rows <= 20
        n = round(pictures.fps)
        pictures.at(n)
        wait_until(lambda: pictures.previews and {n - 1, n, n + 1} <= set(pictures.near))
        for frame in [*pictures.previews.values(), *pictures.near.values(), pictures.near[n].rough() if cell else pictures.near[n]]:
            assert (frame.w * frame.zoom, frame.h * frame.zoom) == (w, h)
            assert len(frame.data) == (frame.w * frame.h + 1024 if cell else w * h * 3)
        assert all(pictures.at(k) is pictures.near[k] for k in (n, n + 1, n, n - 1))
    finally:
        pictures.close()
    wait_until(lambda: not pictures.procs)


def test_frames_around_the_cursor_are_the_right_ones(clips):
    info = media.get_media_info(clips / "big.mp4")
    pictures = trim.Pictures(clips / "big.mp4", media.video_stream(info), 4.0, None, lambda: None)
    pictures.fit(64, 18)
    pictures.at(60)
    wait_until(lambda: set(range(1, 119)) <= set(pictures.near))
    source = _gray(clips / "big.mp4")
    for n in (1, 44, 45, 60, 61, 118):
        f = pictures.near[n]
        gray = subprocess.run(["ffmpeg", "-v", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{f.w}x{f.h}", "-i", "-",
                               "-vf", "scale=64:36,format=gray", "-f", "rawvideo", "-"], input=f.data, capture_output=True, check=True)
        assert _closest_frame(source, gray.stdout) == n
    pictures.at(119)                                            # the end: it doesn't keep asking for frames after it
    wait_until(lambda: 119 in pictures.near and pictures._next_job(None) is None)
    pictures.close()


def test_holding_a_key_never_waits_for_ffmpeg(clips, monkeypatch):
    """On Windows, starting ffmpeg can take a second."""
    real = subprocess.Popen

    def slow(*a, **k):
        time.sleep(1)
        return real(*a, **k)
    info = media.get_media_info(clips / "big.mp4")
    monkeypatch.setattr(subprocess, "Popen", slow)
    pictures = trim.Pictures(clips / "big.mp4", media.video_stream(info), 4.0, None, lambda: None)
    pictures.fit(40, 10)
    slowest = 0
    for n in [*range(0, 100, 25), *range(100), *range(100, 0, -1)]:
        t = time.monotonic()
        pictures.at(n)
        slowest = max(slowest, time.monotonic() - t)
        time.sleep(0.005)
    pictures.close()
    assert slowest < 0.5


def test_frames_are_skipped_when_drawing_is_slow():
    shown = []
    painter = trim.Painter(lambda text, job: (time.sleep(0.1), shown.append(job)))
    jobs = [(trim.Frame(bytes(12), 2, 2), True, (1, 1), n) for n in range(20)]
    for job in jobs:
        painter.paint(job)
        time.sleep(0.01)
    wait_until(lambda: shown and shown[-1] is jobs[-1])
    painter.paint("stop")
    assert len(shown) < 8


def test_previews_of_a_long_file(clips, monkeypatch):
    monkeypatch.setattr(trim, "SEEK_ABOVE", 1)
    monkeypatch.setattr(trim, "MAX_PREVIEWS", 16)
    info = media.get_media_info(clips / "big.mp4")
    pictures = trim.Pictures(clips / "big.mp4", media.video_stream(info), 4.0, None, lambda: None)
    pictures.fit(40, 10)
    wait_until(lambda: len(pictures.previews) == 8)
    pictures.close()
    assert list(pictures.previews)[:4] == [0, 2, 1, 3]           # from all over the file first


def test_the_picture_is_drawn(clips):
    info = media.get_media_info(clips / "big.mp4")
    output = Screen()
    with create_pipe_input() as pipe:
        screen = trim.TrimScreen(clips / "big.mp4", info, 4.0, None, MIB, cell=(10, 20), input=pipe, output=output)
        draw = output.write_raw

        def drawn(data):
            draw(data)
            if len([d for d in output.raw if "\x1bP" in d]) == 1:
                pipe.send_text(ENTER)
        output.write_raw = drawn
        assert screen.run() == (0, 4)
    assert any(d.startswith("\x1b7\x1b[3;") and d.endswith("\x1b8") for d in output.raw)


# ── playing ──

def test_where_the_player_opens():
    assert spot_beside((0, 0, 900), (0, 0, 1920), 854) == (900, 40)
    assert spot_beside((1000, 100, 1900), (0, 0, 1920), 854) == (146, 140)
    assert spot_beside((0, 0, 1920), (0, 0, 1920), 854) == (1066, 40)


@pytest.mark.skipif(shutil.which("ffplay") is None, reason="this FFmpeg has no ffplay")
@pytest.mark.parametrize("name", ["big.mp4", "song.mp3"])
def test_playing_repeats_only_the_part(clips, monkeypatch, name):
    monkeypatch.setenv("SDL_VIDEODRIVER", "dummy")
    monkeypatch.setenv("SDL_AUDIODRIVER", "dummy")
    info, seen = media.get_media_info(clips / name), []
    player = trim.Player(clips / name, info, media.video_stream(info), seen.append)
    player.play(2.0, 3.0)
    try:
        wait_until(lambda: any(a > b + 0.5 for a, b in zip(seen, seen[1:])))        # it jumped back to the start
        assert player.playing and all(2.0 <= t <= 3.0 for t in seen)
    finally:
        player.stop()
    wait_until(lambda: seen[-1] is None)
    assert not player.playing and not player.failed


@pytest.mark.skipif(os.name != "nt", reason="only Windows has launchers like that")
def test_stopping_also_stops_what_a_launcher_started():
    """The ffplay that Chocolatey puts in PATH is a launcher like this one."""
    proc = start_program(["cmd", "/c", "ffmpeg", "-v", "error", "-progress", "pipe:1", "-re", "-f", "lavfi", "-i", "testsrc",
                          "-f", "null", "-"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
    assert proc.stdout.readline()                                   # ffmpeg itself is running
    began = time.monotonic()
    kill_program(proc)
    proc.stdout.read()                                              # ends only when nobody holds the other end any more
    proc.wait()
    assert time.monotonic() - began < 10
