"""Lossless convert: put the same video in another container, with optional verification."""
from __future__ import annotations

__lazy_modules__ = ["questionary", "shutil", "tempfile"]

import os
import tempfile
from datetime import datetime, timezone
from pathlib import Path

import questionary
from rich.markup import escape

from .common import save_config, unique_path
from .ffmpeg import run_ffmpeg
from .media import get_duration, video_stream
from .progress import UI
from .prompts import BACK, qselect_back

# what an MP4 can hold without re-encoding
MP4_VIDEO_OK = {"h264", "hevc", "av1", "mpeg4", "vp9"}
MP4_AUDIO_COPY = {"aac", "ac3", "eac3", "mp3", "alac"}


def plan_audio(acodecs: list, container: str, audio_mode: str) -> tuple:
    """Per-stream audio args that never lose anything unless AAC was asked for.
    Returns (args, lossy, first codec MP4 can't hold or None)."""
    args, lossy, bad = [], False, None
    for i, c in enumerate(acodecs):
        if container == "mp4" and audio_mode == "aac" and c != "aac":
            args += [f"-c:a:{i}", "aac", f"-b:a:{i}", "256k"]
            lossy = True
        elif c.startswith("pcm"):           # LPCM (some Sony models) can't be copied as is, so store it losslessly
            args += [f"-c:a:{i}", "alac" if container == "mp4" else "flac"]
        else:
            if container == "mp4" and c not in MP4_AUDIO_COPY:
                bad = bad or c
            args += [f"-c:a:{i}", "copy"]
    return args, lossy, bad


def creation_meta(info: dict, st) -> list:
    """creation_time from the file date, when the container has none (AVCHD never does)."""
    tags = {k.lower() for k in (info.get("format", {}).get("tags") or {})}
    if "creation_time" in tags:
        return []
    stamp = datetime.fromtimestamp(st.st_mtime, timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000000Z")
    return ["-metadata", f"creation_time={stamp}"]


def stream_hashes(path: Path, n_audio: int, tmp: Path, ui: UI, duration: float) -> list:
    """Hashes of the fully decoded video stream and the first `n_audio` audio streams, independent of container,
    timestamps and packet layout. The file is read once for all of them. murmur3 (128 bit) because the raw video
    is gigabytes and a slow hash like MD5 takes longer than decoding it."""
    outs = [tmp / f"hash_{k}.txt" for k in range(1 + n_audio)]
    tail = ["-f", "hash", "-hash", "murmur3"]
    # skip_manual: MP4 marks a few padding samples at the end of the audio and MKV doesn't, so decode them in both
    args = ["-flags2", "+skip_manual", "-i", str(path), "-map", "0:v:0", "-c:v", "rawvideo", "-fps_mode", "passthrough", *tail, outs[0]]
    for k in range(n_audio):
        args += ["-map", f"0:a:{k}", "-af", "aformat=sample_fmts=s32", "-c:a", "pcm_s32le", *tail, outs[k + 1]]
    run_ffmpeg(args, ui, duration)
    return [o.read_text().strip() for o in outs]


def convert_lossless(inp: Path, dst_dir: Path, stem: str, info: dict, container: str,
                     audio_mode: str, verify: bool, ui: UI) -> Path:
    """Re-wrap video and audio into a new container. Video is never re-encoded."""
    v = video_stream(info)
    if v is None:
        raise RuntimeError("No video stream in this file")
    audios = [s for s in info.get("streams", []) if s.get("codec_type") == "audio"]
    acodecs = [a.get("codec_name", "") for a in audios]
    vcodec = v.get("codec_name", "")
    duration = get_duration(info)

    if container == "mp4" and vcodec not in MP4_VIDEO_OK:
        ui.note(f"[yellow]  {escape(vcodec or 'This video codec')} can't go into MP4 cleanly, using MKV for this file[/yellow]")
        container = "mkv"
    a_args, lossy_audio, bad = plan_audio(acodecs, container, audio_mode)
    if bad:
        ui.note(f"[yellow]  {escape(bad)} audio can't go into MP4 losslessly, using MKV for this file[/yellow]")
        container = "mkv"
        a_args, lossy_audio, _ = plan_audio(acodecs, container, audio_mode)
    ext = ".mp4" if container == "mp4" else ".mkv"

    subs = [s for s in info.get("streams", []) if s.get("codec_type") == "subtitle"]
    sub_args = []
    if container == "mkv" and subs:
        sub_args = ["-map", "0:s?", "-c:s", "copy"]
        for k, sub in enumerate(subs):
            if sub.get("codec_name") == "mov_text":         # MP4's own text subtitles, MKV wants them as SRT
                sub_args += [f"-c:s:{k}", "srt"]
    elif any(sub.get("codec_name") != "hdmv_pgs_subtitle" for sub in subs):
        ui.once("subs", "[dim]Note: subtitles are left out of the MP4, convert to MKV to keep them[/dim]")
    elif subs:
        ui.once("pgs", "[dim]Note: the camera's on-screen date track can't go into MP4, use the date burn-in option to keep the date visible[/dim]")

    st = inp.stat()
    extra = creation_meta(info, st)     # AVCHD files carry no date in the container, keep the recording time
    if container == "mp4" and vcodec == "hevc":
        extra += ["-tag:v", "hvc1"]

    with tempfile.TemporaryDirectory(dir=dst_dir, prefix=".tmp_convert_") as td:
        td = Path(td)
        out_try = td / f"out{ext}"
        ui.stage(f"Converting to {ext[1:].upper()}")
        run_ffmpeg(["-i", str(inp), "-map", "0:v:0", "-map", "0:a?", *sub_args, "-dn",
                    "-c:v", "copy", *a_args, *extra, out_try], ui, duration)

        if verify:
            n_audio = 0 if lossy_audio else len(audios)
            ui.stage("Verifying: reading the original")
            before = stream_hashes(inp, n_audio, td, ui, duration)
            ui.stage("Verifying: reading the result")
            after = stream_hashes(out_try, n_audio, td, ui, duration)
            for k, (a, b) in enumerate(zip(before, after)):
                if a != b:
                    what = f"audio track {k}" if k else "the converted video"
                    raise RuntimeError(f"Verification failed: {what} differs from the original (original is untouched)")
            ui.tag("verified identical" if not lossy_audio else "video verified, audio converted by choice")

        dst = unique_path(dst_dir, stem, ext)
        os.replace(out_try, dst)
    os.utime(dst, (st.st_atime, st.st_mtime))       # keep the file's date
    return dst


def ask_convert_options(config: dict) -> dict:
    """Container, audio handling and verification. Any question can go back to the previous one."""
    YES_NO = [("Yes", True), ("No", False)]
    STAGES = ["container", "audio", "verify"]
    ans: dict = {}
    i, direction = 0, 1
    while 0 <= i < len(STAGES):
        stage = STAGES[i]
        back_ok = i > 0

        if stage == "container":
            val = qselect_back("Convert to", [
                questionary.Choice("MP4  -  plays almost everywhere", "mp4"),
                questionary.Choice("MKV  -  keeps every stream exactly as recorded", "mkv"),
            ], back_ok=back_ok, default=ans.get("container", config.get("convert_container", "mp4")))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["container"] = val

        elif stage == "audio":
            if ans["container"] != "mp4":
                ans["audio"] = "keep"
                i += direction; continue
            val = qselect_back("Audio", [
                questionary.Choice("Keep original audio (lossless)", "keep"),
                questionary.Choice("Convert to AAC 256 kbps (plays on more devices, tiny quality change)", "aac"),
            ], back_ok=back_ok, default=ans.get("audio", config.get("convert_audio", "keep")))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["audio"] = val

        else:  # verify
            val = qselect_back("Verify each file is identical to the original? (decodes both, slower)", YES_NO,
                               back_ok=back_ok, default=ans.get("verify", bool(config.get("verify", True))))
            if val is BACK:
                direction = -1; i -= 1; continue
            ans["verify"] = val

        direction = 1
        i += 1

    config.update({"convert_container": ans["container"], "convert_audio": ans["audio"], "verify": ans["verify"]})
    save_config(config)
    return {"container": ans["container"], "audio": ans["audio"], "verify": ans["verify"]}


def convert_one(path: Path, dest: Path, c: dict, info: dict, ui: UI) -> Path:
    return convert_lossless(path, dest, path.stem, info, c["container"], c["audio"], c["verify"], ui)
