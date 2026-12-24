"""Real encodes of tiny clips."""
import shutil
import subprocess
from fractions import Fraction

import pytest

from ratecap import app, compress
from ratecap.common import MIB


@pytest.mark.parametrize("fmt, codec", [("MP4", "h264"), ("HEVC MP4", "hevc"), ("WebM", "vp9"), ("AV1 MKV", "av1")])
@pytest.mark.parametrize("two_pass", [False, True])
def test_video_fits_the_target(clips, run, probe, make_opts, fmt, codec, two_pass):
    (out,), failed = run([clips / "big.mkv"], opts=make_opts(500_000, fmt, two_pass=two_pass))
    r = probe(out)
    assert not failed and r.video["codec_name"] == codec
    assert 300_000 < r.size <= 500_000
    assert r.duration == pytest.approx(4, abs=0.2)


@pytest.mark.parametrize("fmt", ["HEVC MP4", "WebM"])
def test_a_small_video_never_grows(clips, run, probe, make_opts, fmt):
    src = clips / "small.mp4"
    (out,), _ = run([src], opts=make_opts(25 * MIB, fmt))
    r = probe(out)
    assert r.size <= src.stat().st_size * 1.02
    assert (r.video["width"], r.video["height"]) == (640, 360)      # the picture is not shrunk because of that


def test_a_video_that_fits_is_skipped(clips, run, make_opts):
    results, failed = run([clips / "small.mp4"], opts=make_opts(25 * MIB))
    assert not results and not failed


def test_a_video_that_fits_is_done_when_something_changes(clips, run, make_opts):
    assert run([clips / "small.mp4"], opts=make_opts(25 * MIB, saturation=130.0))[0]
    assert run([clips / "small.mp4"], opts=make_opts(25 * MIB, fps=Fraction(15)))[0]


def test_only_the_container_changes_when_that_is_enough(clips, run, probe, make_opts, monkeypatch):
    monkeypatch.setattr(compress, "compress_video", None)           # an encode would crash
    (out,), _ = run([clips / "small.mkv"], opts=make_opts(25 * MIB))
    assert out.suffix == ".mp4" and probe(out).video["codec_name"] == "h264"


def test_a_phone_video_stays_upright(clips, run, probe, make_opts):
    (out,), _ = run([clips / "phone.mp4"], opts=make_opts(150_000))
    v = probe(out).video
    assert v["height"] > v["width"]


def test_trim(clips, run, probe, make_opts):
    (out,), _ = run([clips / "big.mp4"], opts=make_opts(400_000), trim=(1.0, 1.5))
    r = probe(out)
    assert r.duration == pytest.approx(1.5, abs=0.15) and r.size <= 400_000


def test_trim_audio(clips, run, probe, make_opts):
    (out,), _ = run([clips / "song.mp3"], opts=make_opts(MIB, "M4A"), trim=(5.0, 3.0))
    assert probe(out).duration == pytest.approx(3, abs=0.15)


@pytest.mark.skipif(not compress.has_filter("zscale"), reason="this ffmpeg has no zscale")
def test_hdr_becomes_normal_color(clips, run, probe, make_opts):
    (out,), _ = run([clips / "hdr.mp4"], opts=make_opts(MIB))
    v = probe(out).video
    assert v["color_transfer"] == v["color_primaries"] == v["color_space"] == "bt709" and v["pix_fmt"] == "yuv420p"


def test_a_failing_gpu_falls_back_to_the_cpu(clips, run, probe, make_opts):
    (out,), failed = run([clips / "big.mp4"], opts=make_opts(500_000, encoder="amf"))
    assert not failed and probe(out).size <= 500_000


@pytest.mark.parametrize("fmt", ["MP3", "M4A", "OGG"])
def test_audio(clips, run, probe, make_opts, fmt):
    (out,), _ = run([clips / "song.wav"], opts=make_opts(200_000, fmt))
    assert probe(out).size <= 200_000


@pytest.mark.parametrize("fmt", ["PNG/JPEG", "WebP", "AVIF"])
def test_photo_below_one_mib(clips, run, probe, make_opts, fmt):
    (out,), failed = run([clips / "photo.png"], opts=make_opts(200_000, fmt))
    assert not failed and probe(out).size <= 200_000


@pytest.mark.parametrize("container", ["mp4", "mkv"])
def test_convert_and_verify(clips, run, container):
    (out,), failed = run([clips / "big.mkv" if container == "mp4" else clips / "big.mp4"], "convert",
                         convert={"container": container, "audio": "keep", "verify": True})
    assert not failed and out.suffix == f".{container}"


def test_bulk_with_a_broken_file(clips, tmp_path, run, make_opts):
    folder = tmp_path / "in"
    (folder / "sub").mkdir(parents=True)
    for name in ("big.mp4", "phone.mp4", "silent.mp4", "small.mp4", "broken.mp4"):
        shutil.copy(clips / name, folder)
    shutil.copy(clips / "big.mp4", folder / "sub")
    results, failed = run([folder], workers=3, opts=make_opts(300_000, two_pass=True))
    assert [f["title"] for f in failed] == ["broken.mp4"]
    assert len(results) >= 3 and len(set(results)) == len(results)
    assert all(0 < r.stat().st_size <= 300_000 for r in results)
    assert not list((tmp_path / "out").rglob(".tmp_*"))


def test_mixed_folder(clips, tmp_path):
    folder = tmp_path / "in"
    folder.mkdir()
    for name in ("small.mp4", "tiny.jpg", "photo.png", "song.mp3"):
        shutil.copy(clips / name, folder)
    for kind, n in (("video", 1), ("image", 2), ("audio", 1)):
        src = app.read_source([str(folder)], tmp_path / "out", kind=kind, quiet=True)
        assert (src.kind, len(src.local)) == (kind, n)
    several = app.read_source([str(folder / "tiny.jpg"), str(folder / "photo.png")], tmp_path / "out", quiet=True)
    assert several.kind == "image" and several.several


def test_originals_are_untouched(clips, run, make_opts):
    before = (clips / "big.mp4").read_bytes()
    run([clips / "big.mp4"], opts=make_opts(500_000))
    assert (clips / "big.mp4").read_bytes() == before


def test_a_target_that_is_too_small_is_refused(clips, run, make_opts):
    results, failed = run([clips / "big.mp4"], opts=make_opts(5_000))
    assert not results and len(failed) == 1


def test_ffmpeg_is_found():
    assert subprocess.run(["ffmpeg", "-version"], capture_output=True).returncode == 0
