"""Pure functions: reading sizes, times, links and settings."""
import json
from fractions import Fraction

import pytest

from ratecap import options
from ratecap.app import split_paths
from ratecap.common import MIB, fmt_size, fmt_time, load_config, parse_size, parse_time, unique_path
from ratecap.compress import fixed_scale, pick_fps, soundtrack_kbps, video_enc_args
from ratecap.youtube import parse_link


@pytest.mark.parametrize("text, n", [
    ("25", 25 * MIB), ("1.5", 1.5 * MIB), ("1,5", 1.5 * MIB), ("500 KB", 500_000), ("500kb", 500_000), ("25MB", 25_000_000),
    ("0.5 GiB", 512 * MIB), (".5", MIB // 2), ("0", None), ("", None), ("abc", None), ("5 bananas", None), ("-3", None)])
def test_parse_size(text, n):
    assert parse_size(text) == n


@pytest.mark.parametrize("n, text", [(25 * MIB, "25 MiB"), (500_000, "500 KB"), (25_000_000, "25 MB"), (3 * MIB // 2, "1.5 MiB")])
def test_fmt_size(n, text):
    assert fmt_size(n) == text


@pytest.mark.parametrize("text, sec", [
    ("83", 83), ("1:23", 83), ("1:02:03.5", 3723.5), ("0:00", 0), ("", None), ("1:2:3:4", None), ("x", None), ("1:-5", None)])
def test_parse_time(text, sec):
    assert parse_time(text) == sec


def test_fmt_time():
    assert [fmt_time(x) for x in (83, 83.5, 59.96, 3723)] == ["1:23", "1:23.5", "1:00", "1:02:03"]


def test_split_paths(tmp_path):
    a, b = tmp_path / "a b.mp4", tmp_path / "c.mp4"
    a.touch(), b.touch()
    assert split_paths(f'"{a}" "{b}"') == [str(a), str(b)]
    assert split_paths(f'"{a}"') == [str(a)]
    assert split_paths(str(a)) == [str(a)]
    assert split_paths("") == [""]


def test_parse_link():
    assert parse_link("https://youtu.be/abc?list=PL1")["list_id"] == "PL1"
    assert parse_link("youtube.com/shorts/abc")["video_id"] == "abc"
    assert parse_link("https://example.com/watch?v=abc") is None
    assert parse_link("C:\\clips\\a.mp4") is None


def test_unique_path(tmp_path):
    assert [unique_path(tmp_path, "a", ".mp4").name for _ in range(3)] == ["a.mp4", "a_1.mp4", "a_2.mp4"]


def test_parse_fps():
    assert options.parse_fps("29.97") == Fraction(30000, 1001)
    assert options.parse_fps("30000/1001") == Fraction(30000, 1001)
    assert options.parse_fps("30") == 30
    assert options.parse_fps("auto") == "auto"
    assert options.parse_fps("fast") is None and options.parse_fps("0") is None


def test_parse_resolution():
    assert [options.parse_resolution(x) for x in ("720p", "1080", "4K", "auto", "Original")] == [720, 1080, 2160, "auto", "original"]
    assert [options.parse_resolution(x) for x in ("big", "0", "-720", "p", "", None, True)] == [None] * 7


def test_fixed_scale():
    for w, h, out in ((1920, 1080, (1280, 720)), (1080, 1920, (720, 1280)), (640, 360, (640, 360)), (3840, 2160, (1280, 720))):
        f = fixed_scale(720, w, h)
        assert (int(w * f) // 2 * 2, int(h * f) // 2 * 2) == out
    assert fixed_scale("auto", 1920, 1080) is None and fixed_scale("original", 1920, 1080) == 1


def test_settings_from_an_older_version_still_work():
    o = options.saved_to_opts({"target": 10**7, "format": "MP4", "level": "fast"}, "video")
    assert (o["resolution"], o["sound"]) == ("auto", "keep")


def test_adaptive_fps_only_when_needed():
    assert pick_fps(Fraction(60), "auto", 20_000, 1920, 1080, "x264")[0] == 60
    assert pick_fps(Fraction(60), "auto", 1_500, 1920, 1080, "x264")[0] == 30
    assert pick_fps(Fraction(30), Fraction(60), 9_000, 1920, 1080, "x264")[0] == 30


def test_soundtrack_grows_with_the_budget():
    a = {"bit_rate": "320000"}
    assert [soundtrack_kbps(a, "aac", b) for b in (200, 1100, 3500, 50_000)] == [32, 128, 210, 256]
    assert soundtrack_kbps(a, "libopus", 50_000) == 192
    assert soundtrack_kbps({"bit_rate": "96000"}, "aac", 50_000) == 128
    assert soundtrack_kbps(None, "aac", 50_000) == 0


@pytest.mark.parametrize("family", ["h264_nvenc", "hevc_amf", "av1_qsv"])
def test_gpu_arguments(family):
    args = video_enc_args(family, family, "normal", 5000)
    assert args[1] == family and "5000k" in args
    assert ("-maxrate" in args) == (not family.endswith("nvenc"))


def test_settings_survive_the_config_file(make_opts):
    o = make_opts(500_000, fps=Fraction(30000, 1001), saturation=130.0, resolution=720, sound="even")
    config = {}
    options.remember(config, "video", o)
    assert options.last_opts(load_config(), "video") == o
    assert options.last_opts(load_config(), "image") is None


@pytest.mark.parametrize("bad", [
    None, 5, [], {"video": 3}, {"video": {}}, {"video": {"target": "x", "format": "MP4", "level": "fast"}},
    {"video": {"target": 1e7, "format": "MP4", "level": "fast"}}, {"video": {"target": 10**7, "format": "MP4", "level": []}},
    {"video": {"target": 10**7, "format": ["MP4"], "level": "fast"}}, {"video": {"target": 10**7, "format": "WebP", "level": "fast"}},
    {"video": {"target": 10**7, "format": "MP4", "level": "fast", "resolution": "huge"}},
    {"video": {"target": 10**7, "format": "MP4", "level": "fast", "sound": ["mute"]}}])
def test_nonsense_in_the_config_file_is_ignored(own_config, bad):
    own_config.write_text(json.dumps({"last": bad, "presets": bad}), encoding="utf-8")
    config = load_config()
    assert options.last_opts(config, "video") is None
    assert options.presets_for(config, "video")             # the built-in ones are still there


def test_presets(make_opts):
    for kind in ("video", "audio", "image"):
        assert options.presets_for({}, kind)
    config = {}
    options.save_preset(config, "Balanced", "video", make_opts(5 * MIB))
    options.save_preset(config, "balanced", "video", make_opts(6 * MIB))
    mine = [o for n, o in options.presets_for(load_config(), "video") if n.lower() == "balanced"]
    assert [o["target"] for o in mine] == [6 * MIB]


def test_a_missing_gpu_falls_back_to_the_cpu(monkeypatch, make_opts):
    monkeypatch.setattr(options, "gpu_encoders", lambda base: [])
    assert options.check_encoder(make_opts(MIB, encoder="amf"))["encoder"] == "cpu"
