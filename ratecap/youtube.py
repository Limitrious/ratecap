"""YouTube links: reading them, asking what to download, and downloading with yt-dlp."""
from __future__ import annotations

__lazy_modules__ = ["questionary", "re", "shutil", "urllib.parse"]

import re
import shutil
from pathlib import Path
from urllib.parse import parse_qs, urlparse

import questionary
from rich.markup import escape

from .common import console, fmt_duration
from .progress import UI, YT_TIP
from .prompts import BACK, ask, choose_items, kv, qconfirm, qselect_back

YT_HOSTS = {"youtube.com", "www.youtube.com", "m.youtube.com", "music.youtube.com", "youtu.be"}
VIDEO_HEIGHTS = [2160, 1440, 1080, 720, 480, 360, 240]
BIG_PLAYLIST = 50


class DownloadFailed(RuntimeError):
    pass


def parse_link(raw: str) -> dict | None:
    """Return {url, video_id, list_id} for a YouTube link, else None."""
    raw = raw.strip()
    if raw.lower().startswith(tuple(h + "/" for h in YT_HOSTS)):
        raw = "https://" + raw
    try:
        u = urlparse(raw)
        host = (u.hostname or "").lower()
    except ValueError:
        return None
    if u.scheme not in ("http", "https") or host not in YT_HOSTS:
        return None
    qs = parse_qs(u.query)
    parts = [p for p in u.path.split("/") if p]
    video_id = None
    if host == "youtu.be":
        video_id = parts[0] if parts else None
    elif parts and parts[0] == "watch":
        video_id = (qs.get("v") or [None])[0]
    elif len(parts) >= 2 and parts[0] in ("shorts", "live", "embed", "v"):
        video_id = parts[1]
    list_id = (qs.get("list") or [None])[0]
    if not video_id and not list_id:
        return None
    return {"url": raw, "video_id": video_id, "list_id": list_id}


def single_video_url(link: dict) -> str:
    """The link with the playlist part removed."""
    return f"https://www.youtube.com/watch?v={link['video_id']}"


def _ytdlp():
    try:
        import yt_dlp
        return yt_dlp
    except ImportError:
        return None


class _QuietLogger:
    """yt-dlp would print straight to the terminal and fight the progress bar; we show errors ourselves."""
    def debug(self, msg): pass
    def info(self, msg): pass
    def warning(self, msg): pass
    def error(self, msg): pass


def _ydl_base() -> dict:
    opts = {"quiet": True, "no_warnings": True, "noprogress": True, "logger": _QuietLogger()}
    runtimes = {n: {} for n in ("deno", "node", "bun") if shutil.which(n)}
    if runtimes:
        opts["js_runtimes"] = runtimes
    return opts


def _clean_err(e: Exception) -> str:
    msg = re.sub(r"\x1b\[[0-9;]*m", "", str(e))           # yt-dlp colors its messages
    return msg.replace("ERROR: ", "").strip()[:500] + "\n" + YT_TIP


def fetch_info(url: str, *, playlist: bool = False) -> dict:
    yt = _ytdlp()
    opts = {**_ydl_base(), "skip_download": True, "noplaylist": not playlist}
    if playlist:
        opts["extract_flat"] = "in_playlist"
    try:
        with yt.YoutubeDL(opts) as ydl:
            return ydl.extract_info(url, download=False)
    except yt.utils.YoutubeDLError as e:
        raise DownloadFailed(_clean_err(e)) from None


def _res(f: dict) -> int | None:
    w, h = f.get("width"), f.get("height")
    return min(w, h) if w and h else h      # same meaning as YouTube's "1080p" (short side)


def build_selection(plan: dict) -> dict:
    """yt-dlp format options for the chosen mode/quality."""
    if plan["audio_only"]:
        abr = plan["abr"]
        return {"format": f"bestaudio[abr<={abr}]/worstaudio/best" if abr else "bestaudio/best"}
    cap = f"res:{plan['height']}" if plan["height"] else "res"
    return {"format": "bv*+ba/b", "format_sort": [cap, "vcodec:h264", "acodec:aac"]}


def download_one(url: str, dest_dir: Path, prefix: str, plan: dict, ui: UI, label: str) -> Path:
    yt = _ytdlp()
    state = {"downloading": False}

    def on_progress(d):
        if d["status"] == "downloading":
            if not state["downloading"]:
                state["downloading"] = True
                ui.stage(f"{label} · downloading")
            total = d.get("total_bytes") or d.get("total_bytes_estimate")
            if total:
                ui.tick(d.get("downloaded_bytes", 0) / total)
        elif d["status"] == "finished":
            state["downloading"] = False

    def on_pp(d):
        if d["status"] == "started":
            ui.stage(f"{label} · processing")
            ui.tick(0.99)

    opts = {
        **_ydl_base(),
        **build_selection(plan),
        "noplaylist": True,
        "paths": {"home": str(dest_dir)},
        "outtmpl": {"default": f"{prefix}%(title).120s.%(ext)s"},
        "windowsfilenames": True,
        "progress_hooks": [on_progress],
        "postprocessor_hooks": [on_pp],
        "merge_output_format": "mkv" if plan["compress"] else "mp4",
    }
    if plan["audio_only"] and not plan["compress"]:
        opts["postprocessors"] = [{"key": "FFmpegExtractAudio", "preferredcodec": "m4a",
                                   "preferredquality": str(plan["abr"] or 192)}]

    try:
        with yt.YoutubeDL(opts) as ydl:
            info = ydl.extract_info(url, download=True)
    except yt.utils.YoutubeDLError as e:
        raise DownloadFailed(_clean_err(e)) from None
    done = (info.get("requested_downloads") or [{}])[0].get("filepath")
    if not done or not Path(done).is_file():
        raise DownloadFailed("Download finished but the file wasn't found")
    return Path(done)


def ask_youtube_options(entries: list, heights: list, resume: dict | None = None, can_back: bool = False) -> dict:
    """Download mode, quality and whether to compress afterward. Any question can go back to the one
    before it. With `resume` (an earlier result of this same function), starts already answered and
    lands straight on "Compress it after downloading?" instead of redoing mode/quality too \u2014 this is
    what lets a LATER wizard (ask_options) send someone back here without redoing the playlist lookup
    that sits before this in youtube_flow. With can_back, backing out of the very first question
    (mode, or "compress" when resuming) returns BACK instead of asking it."""
    best = max(heights) if heights else None
    caps = [h for h in VIDEO_HEIGHTS if best is None or h < best]
    best_txt = f"Best available ({best}p)" if best else "Best available"
    suffix = "" if len(entries) == 1 else "  (per video, lower if it has less)"

    STAGES = ["mode", "quality", "compress"]
    ans: dict = {}
    i = len(STAGES) - 1 if resume else 0
    if resume:
        ans["mode"] = "audio" if resume["audio_only"] else "video"
        ans["height"], ans["abr"] = resume.get("height", 0), resume.get("abr", 0)
        ans["compress"] = resume.get("compress", True)

    while i < len(STAGES):
        if i < 0:
            return BACK
        stage = STAGES[i]
        back_ok = i > 0 or (i == 0 and can_back)

        if stage == "mode":
            val = qselect_back("Download as", [
                questionary.Choice("Video (with audio)", "video"),
                questionary.Choice("Audio only", "audio"),
            ], back_ok=back_ok, default=ans.get("mode"))
            if val is BACK:
                i -= 1; continue
            ans["mode"] = val

        elif stage == "quality":
            if ans["mode"] == "audio":
                val = qselect_back("Audio quality", [
                    questionary.Choice("Best available", 0),
                    questionary.Choice("Standard (up to 128 kbps)", 128),
                    questionary.Choice("Small (up to 64 kbps)", 64),
                ], back_ok=back_ok, default=ans.get("abr", 0))
                if val is BACK:
                    i -= 1; continue
                ans["abr"], ans["height"] = val, 0
            else:
                val = qselect_back("Video quality", [
                    questionary.Choice(best_txt + suffix, 0),
                    *[questionary.Choice(f"{h}p" + suffix, h) for h in caps],
                ], back_ok=back_ok, default=ans.get("height", 0))
                if val is BACK:
                    i -= 1; continue
                ans["height"], ans["abr"] = val, 0

        else:  # compress
            val = qselect_back("Compress it after downloading?", [("Yes", True), ("No", False)],
                               back_ok=back_ok, default=ans.get("compress", True))
            if val is BACK:
                i -= 1; continue
            ans["compress"] = val

        i += 1

    return {"audio_only": ans["mode"] == "audio", "height": ans["height"], "abr": ans["abr"],
            "compress": ans["compress"]}


def youtube_flow(link: dict) -> dict | None:
    """Ask everything about a YouTube link. Returns a plan, or None to go back to the input prompt."""
    if _ytdlp() is None:
        console.print('[red]yt-dlp is not installed →[/red] pip install -U "yt-dlp[default]"')
        return None
    if not shutil.which("deno") and not shutil.which("node") and not shutil.which("bun"):
        console.print("[dim]Tip: yt-dlp wants a JavaScript runtime (Deno recommended) for full YouTube support - "
                      "some qualities may be missing without one.[/dim]")

    url = link["url"]
    entries = None          # playlist entries, or None for a single video
    folder = None

    # ── playlist check ───────────────────────────────────────────────────────
    if link["list_id"]:
        try:
            with console.status("[accent.bold]Reading playlist..."):
                pl = fetch_info(url, playlist=True)
            items = [e for e in (pl.get("entries") or []) if e and e.get("id")]
        except DownloadFailed as e:
            items, pl = [], {}
            if link["video_id"]:
                console.print(f"[yellow]Couldn't read the playlist - downloading just this video.[/yellow]\n[dim]{escape(str(e))}[/dim]")
            else:
                console.print(f"[red]Couldn't read the playlist:[/red] {escape(str(e))}")
                return None

        if items:
            n = len(items)
            title = pl.get("title") or "playlist"
            kind_txt = "auto-generated mix" if link["list_id"].startswith(("RD", "UL")) else "playlist"
            console.print(f"\n[bold yellow]! This link contains a whole {kind_txt}:[/] {escape(title)}  [bold]{n} videos[/]")
            console.print("[yellow]Downloading all of it can take a long time and a lot of disk space.[/yellow]")
            whole = ask(qconfirm("Download from the playlist?", default=False))
            if whole:
                labels = [f"{i + 1:>3}. {(e.get('title') or e['id'])[:70]}"
                          + (f"  ({fmt_duration(e['duration'])})" if e.get("duration") else "")
                          for i, e in enumerate(items)]
                items = [items[i] for i in choose_items(labels, "videos")]
                if len(items) > BIG_PLAYLIST:
                    whole = ask(qconfirm(f"That's {len(items)} videos, are you really sure?", default=False))
            if whole:
                entries = [{"url": f"https://www.youtube.com/watch?v={e['id']}", "title": e.get("title") or e["id"]}
                           for e in items]
                yt = _ytdlp()
                folder = yt.utils.sanitize_filename(title, restricted=False)[:100].strip(" .") or "playlist"
            elif link["video_id"]:
                url = single_video_url(link)
                kv("Playlist", "removed from the link, downloading just the video")
            else:
                console.print("[yellow]This link is a playlist only, there's no single video in it.[/yellow]")
                return None
        elif link["video_id"]:
            url = single_video_url(link)
        else:
            console.print("[yellow]That playlist looks empty.[/yellow]")
            return None

    # ── single video info ────────────────────────────────────────────────────
    heights, duration = [], None
    if entries is None:
        try:
            with console.status("[accent.bold]Reading video info..."):
                info = fetch_info(url)
        except DownloadFailed as e:
            console.print(f"[red]Can't read that video:[/red] {escape(str(e))}")
            return None
        if info.get("is_live"):
            console.print("[yellow]Live streams aren't supported.[/yellow]")
            return None
        title, duration = info.get("title") or "video", info.get("duration")
        kv("Video", f"{escape(title)}  [dim]({fmt_duration(info.get('duration'))})[/]")
        entries = [{"url": url, "title": title}]
        heights = sorted({r for f in info.get("formats", []) if f.get("vcodec") not in (None, "none")
                          for r in [_res(f)] if r})

    opts = ask_youtube_options(entries, heights)
    return {"entries": entries, "folder": folder, "_heights": heights, "duration": duration, **opts}
