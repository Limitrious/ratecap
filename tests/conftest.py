"""Tiny generated clips, so the tests need nothing but ffmpeg."""
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from ratecap import app, common, media, options    # noqa: E402
from ratecap.compress import format_named                   # noqa: E402


def ff(*args):
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin", "-y", *map(str, args)], check=True)


VIDEO = ("-f", "lavfi", "-i")
X264 = ("-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p")
HDR = "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:log-level=error"


@pytest.fixture(scope="session")
def clips(tmp_path_factory):
    d = tmp_path_factory.mktemp("clips")
    noisy = "testsrc2=s=640x360:r=30:d=4,noise=alls=25:allf=t"
    sine = ("-f", "lavfi", "-i", "sine=f=440:d=4", "-ac", "2")
    ff(*VIDEO, noisy, *sine, *X264, "-crf", "18", "-c:a", "aac", "-b:a", "128k", d / "big.mp4")
    ff(*VIDEO, "testsrc2=s=640x360:r=30:d=4", *sine, *X264, "-crf", "35", "-c:a", "aac", "-b:a", "64k", d / "small.mp4")
    ff("-i", d / "big.mp4", "-c", "copy", d / "big.mkv")
    ff("-i", d / "small.mp4", "-c", "copy", d / "small.mkv")
    ff("-display_rotation", "90", "-i", d / "big.mp4", "-c", "copy", d / "phone.mp4")
    ff(*VIDEO, "testsrc2=s=640x360:r=30:d=2", *X264, "-crf", "20", d / "silent.mp4")
    ff(*VIDEO, "testsrc2=s=320x180:r=25:d=2,format=yuv420p10le", "-c:v", "libx265", "-x265-params", HDR,
       "-color_primaries", "bt2020", "-color_trc", "smpte2084", "-colorspace", "bt2020nc", d / "hdr.mp4")
    ff(*VIDEO, "anoisesrc=d=20:c=pink", "-ac", "2", d / "song.wav")
    ff("-i", d / "song.wav", "-b:a", "192k", d / "song.mp3")
    ff(*VIDEO, "testsrc2=s=1600x1200,noise=alls=60", "-frames:v", "1", d / "photo.png")
    ff(*VIDEO, "testsrc2=s=320x240", "-frames:v", "1", d / "tiny.jpg")
    ff(*VIDEO, "testsrc2=s=1200x900,noise=alls=40,format=rgba,geq=r='r(X,Y)':g='g(X,Y)':b='b(X,Y)'"
       ":a='255*lt(hypot(X-600,Y-450),350)'", "-frames:v", "1", d / "cutout.png")
    ff("-i", d / "photo.png", "-pix_fmt", "rgba", d / "solid.png")
    ff(*VIDEO, "sine=f=300:d=24:r=44100,volume='if(between(t,8,16),7,0.6)':eval=frame", "-ac", "2", d / "uneven.wav")
    ff("-i", d / "small.mp4", "-i", d / "uneven.wav", "-c:v", "copy", "-c:a", "aac", "-shortest", d / "uneven.mp4")
    (d / "broken.mp4").write_bytes((d / "big.mp4").read_bytes()[:20_000])
    return d


@pytest.fixture(autouse=True)
def own_config(tmp_path, monkeypatch):
    """Never touch the real config.json, and never open the trim screen in the terminal the tests run in."""
    monkeypatch.setattr(options, "screen_works", lambda: False)
    monkeypatch.setattr(common, "CONFIG_FILE", tmp_path / "config.json")
    monkeypatch.setattr(common, "LEGACY_CONFIG_FILE", tmp_path / "old.json")
    return tmp_path / "config.json"


class Probe:
    def __init__(self, path):
        self.path, self.info = Path(path), media.get_media_info(path)
        self.size = self.path.stat().st_size
        self.video, self.audio = media.video_stream(self.info), media.audio_stream(self.info)

    @property
    def duration(self):
        return media.get_duration(self.info)


@pytest.fixture
def probe():
    return Probe


@pytest.fixture
def make_opts():
    def make(target, fmt="MP4", **more):
        return {"target": target, "fmt": format_named(fmt), "level": "fastest", "encoder": "cpu", "two_pass": False,
                "resolution": "auto", "fps": "original", "saturation": 100.0, "sound": "keep", **more}
    return make


@pytest.fixture
def run(tmp_path):
    """Run a job the way the program does: run([files], opts=...) -> (results, failures)."""
    def go(paths, action="compress", workers=1, **settings):
        src = app.read_source([str(p) for p in paths], tmp_path / "out", quiet=True)
        job = app.make_job(action, src, tmp_path / "out", **settings)
        job.workers = workers
        return app.process(job)
    return go


@pytest.fixture
def answers(monkeypatch):
    """Answer the menus from a list. Each answer is the start of a menu choice's text, or the text to type."""
    def feed(*replies):
        left = list(replies)

        def ask(question):
            want = left.pop(0)
            choices = getattr(question, "ratecap_choices", None)
            if choices is None or not isinstance(want, str):
                return want
            for c in choices:
                if str(getattr(c, "title", c)).startswith(want):
                    return c.value
            raise AssertionError(f"{want!r} is not one of {[c.title for c in choices]}")

        from ratecap import options, prompts

        class Fake:
            def __init__(self, choices=None):
                if choices is not None:
                    self.ratecap_choices = choices

        import ratecap.avchd, ratecap.youtube               # noqa: E401
        for m in (prompts, app, ratecap.avchd, ratecap.youtube):
            monkeypatch.setattr(m, "ask", ask)
        for m in (prompts, app, ratecap.avchd):
            monkeypatch.setattr(m, "qselect", lambda message, choices, default=None: Fake(choices))
            monkeypatch.setattr(m, "qtext", lambda *a, **k: Fake())
        # every module that asks: a real prompt can't even be created on Windows without a console window
        for m, name in ((app, "qconfirm"), (app, "qpath"), (ratecap.avchd, "qconfirm")):
            monkeypatch.setattr(m, name, lambda *a, **k: Fake())
        monkeypatch.setattr(options, "gpu_encoders", lambda base: [])       # the same menus with and without a GPU
        return left
    return feed
