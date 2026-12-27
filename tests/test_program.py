"""The program as a person uses it: menus with scripted answers, and the command line."""
import shutil
from pathlib import Path

import pytest
from conftest import ff

from ratecap import app, cli, desktop
from ratecap.avchd import find_font
from ratecap.common import MIB, load_config, save_config


@pytest.fixture
def out(tmp_path):
    save_config({"output_folder": str(tmp_path / "out")})
    return tmp_path / "out"


def files(folder):
    return sorted(p.name for p in folder.rglob("*") if p.is_file())


def test_menus_then_same_as_last_time(clips, out, answers, probe):
    left = answers("Compress", "Choose the settings", "Custom", "500 KB", "MP4", "fastest", "No", "720p", "Keep original", "100",
                   "Mute", "Process something else",
                   str(clips / "big.mkv"), "Compress", "Same as last time", "Quit")
    app.interactive([str(clips / "big.mp4")])
    assert not left
    assert files(out) == ["big_compressed.mp4", "big_compressed_1.mp4"]
    last = load_config()["last"]["video"]
    assert (last["target"], last["resolution"], last["sound"]) == (500_000, 720, "mute")
    assert all(probe(p).audio is None for p in out.rglob("*.mp4"))


def test_trim_in_the_menus(clips, out, answers, probe):
    # in the settings, in the first menu (also after changing one's mind), and without compressing
    for replies in (["Compress", "Trim it first", "0:01", "0:02", "Quick share"],
                    ["Trim it first", "0:01", "0:02", "<< Back", "Trim it first", "b", "Trim it first", "0:01", "0:02",
                     "Compress", "Quick share"],
                    ["Trim it first", "0:01", "0:02", "Just save it"]):
        left = answers(*replies, "Quit")
        app.interactive([str(clips / "big.mp4")])
        assert not left
    assert files(out) == ["big_compressed.mp4", "big_compressed_1.mp4", "big_trimmed.mp4"]
    assert all(probe(p).duration == pytest.approx(1, abs=0.15) for p in out.rglob("*.mp4"))
    left = answers("Trim it first", "5", "8", "Just save it", "Quit")
    app.interactive([str(clips / "song.mp3")])
    assert not left and probe(out / "trimmed" / "song_trimmed.mp3").duration == pytest.approx(3, abs=0.1)


def test_going_back(clips, out, answers):
    left = answers("Compress", "Choose the settings", "1 MiB", "<< Back", "<< Back", "Trim it first", "b", "Quick share",
                   False,                                       # it already fits: don't compress it anyway
                   str(clips / "tiny.jpg"), "Web page", "Quit")
    app.interactive([str(clips / "small.mp4")])
    assert not left
    assert files(out) == ["tiny_compressed.webp"]


def test_a_folder_of_photos(clips, tmp_path, out, answers):
    folder = tmp_path / "trip"
    folder.mkdir()
    shutil.copy(clips / "photo.png", folder)
    shutil.copy(clips / "photo.png", folder / "photo 2.png")
    shutil.copy(clips / "small.mp4", folder)
    left = answers("2 photos", "All", "Web page", "One at a time", "Quit")
    app.interactive([str(folder)])
    assert not left
    assert files(out / "compressed" / "trip") == ["photo 2_compressed.webp", "photo_compressed.webp"]


def test_retry_and_preset(clips, tmp_path, out, answers, monkeypatch):
    calls = []
    real = app.compress_one

    def flaky(*a, **k):
        calls.append(1)
        if len(calls) == 1:
            raise RuntimeError("no luck")
        return real(*a, **k)

    monkeypatch.setattr(app, "compress_one", flaky)
    copied = []
    monkeypatch.setattr(desktop, "can_copy_files", lambda n: True)
    monkeypatch.setattr(desktop, "copy_files", lambda paths: copied.extend(paths) or True)
    left = answers("Quick share", "Retry", "Copy the file", "Save these settings", "Tiny", "Quit")
    app.interactive([str(clips / "photo.png")])
    assert not left and len(copied) == 1 and len(files(out)) == 1
    assert load_config()["presets"][0]["name"] == "Tiny"


def test_command_line(clips, tmp_path):
    out = tmp_path / "x"
    assert cli.main([str(clips / "big.mp4"), "--size", "500KB", "--level", "fastest", "--start", "1", "--output", str(out)]) == 0
    (made,) = out.rglob("*.mp4")
    assert made.stat().st_size <= 500_000
    assert cli.main([str(clips / "big.mp4"), "--convert", "mkv", "--output", str(out)]) == 0
    assert cli.main([str(clips / "photo.png"), "--preset", "web page", "--output", str(out)]) == 0
    assert files(out) == ["big.mkv", "big_compressed.mp4", "photo_compressed.webp"]


def test_resolution_and_sound_on_the_command_line(clips, tmp_path, probe):
    out = tmp_path / "x"
    assert cli.main([str(clips / "big.mp4"), "--size", "1", "--level", "fastest", "--resolution", "240p", "--sound", "mute",
                     "--output", str(out)]) == 0
    r = probe(next(out.rglob("*.mp4")))
    assert (r.video["width"], r.video["height"], r.audio) == (426, 240, None)


@pytest.mark.parametrize("args", [
    ["--size", "10"], ["{f}", "--size", "lots"], ["{f}", "--level", "fast"], ["{f}", "--size", "1", "--format", "nope"]])
def test_wrong_options_stop_with_a_message(clips, args):
    with pytest.raises(SystemExit) as e:
        cli.main([a.replace("{f}", str(clips / "small.mp4")) for a in args])
    assert e.value.code == 2


@pytest.mark.parametrize("args", [
    ["nothing.mp4", "--size", "1"], ["{f}", "--size", "1", "--format", "webp"], ["{f}", "--preset", "nope"], ["{f}", "--last"],
    ["{f}", "--size", "1", "--format", "mp3", "--sound", "mute"], ["{f}", "--size", "1", "--format", "mp3", "--resolution", "720p"],
    ["{f}", "--size", "1", "--start", "3", "--end", "2"], ["https://youtu.be/abc", "--size", "1"]])
def test_impossible_requests_stop_with_a_message(clips, args):
    assert cli.main([a.replace("{f}", str(clips / "small.mp4")) for a in args]) == 2


def test_a_failed_file_gives_an_exit_code(clips, tmp_path):
    assert cli.main([str(clips / "big.mp4"), "--size", "5KB", "--output", str(tmp_path / "x")]) == 1
    assert MIB == 1_048_576 and not files(tmp_path / "x")


@pytest.fixture
def card(clips, tmp_path):
    """A camcorder card with two clips that carry no recording date."""
    stream = tmp_path / "AVCHD" / "BDMV" / "STREAM"
    stream.mkdir(parents=True)
    for n in (1, 2):
        ff("-i", clips / "small.mp4", "-c", "copy", "-f", "mpegts", stream / f"0000{n}.MTS")
    return tmp_path / "AVCHD"


@pytest.mark.skipif(find_font() is None, reason="no font to draw the date with")
def test_handycam_burn_in(card, out, answers):
    left = answers("All", True, "Keep high quality", "Use the file's modified date", "High quality", "Fast", "Keep original",
                   "One at a time", "Process something else",
                   str(card), "All", True, "Compress to a target size", "Use the file's modified date", "Quick share",
                   "One at a time", "Quit")
    app.interactive([str(card)])
    assert not left
    assert files(out / "avchd_datecode" / "handycam") == ["00001_datecode.mp4", "00002_datecode.mp4"]
    assert files(out / "avchd_compressed" / "handycam") == ["00001_compressed.mp4", "00002_compressed.mp4"]


def test_handycam_convert(card, out, answers):
    answers("All", False, "Convert without", "MKV", "Yes", "One at a time", "Quit")
    app.interactive([str(card)])
    assert files(out / "avchd_converted" / "handycam") == ["00001.mkv", "00002.mkv"]


def test_youtube_download_then_compress(clips, out, answers, monkeypatch):
    plan = {"entries": [{"url": "u", "title": "clip"}], "folder": None, "_heights": [], "duration": 4, "audio_only": False,
            "height": 0, "abr": 0, "compress": True}
    monkeypatch.setattr(app, "youtube_flow", lambda link: dict(plan))
    monkeypatch.setattr(app, "download_one", lambda url, folder, *a: Path(shutil.copy(clips / "big.mkv", folder / "clip.mkv")))
    left = answers("Trim it first", "1", "2", "Quick share", "Quit")
    app.interactive(["https://youtu.be/abc"])
    assert not left and files(out) == ["clip_compressed.mp4"]
