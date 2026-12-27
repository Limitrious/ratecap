"""One job from start to finish: read the input, ask what to do, process the files, offer what's next."""
from __future__ import annotations

__lazy_modules__ = ["questionary", "re", "rich.panel", "rich.progress", "rich.table", "shutil", "tempfile"]

import os
import queue
import re
import shutil
import subprocess
import tempfile
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path

import questionary
from rich.console import Group
from rich.markup import escape
from rich.panel import Panel
from rich.progress import (
    BarColumn, Progress, SpinnerColumn, TaskProgressColumn, TextColumn, TimeElapsedColumn, TimeRemainingColumn,
)
from rich.table import Column, Table

from . import desktop
from .avchd import MTS_EXTS, ask_burn, ask_burn_quality, burn_quality, find_avchd_stream, plan_burn, scan_clips
from .common import (
    DEFAULT_OUTPUT_FOLDER, _int, console, cpu_count, ffmpeg_threads, fmt_bytes, fmt_duration, fmt_secs, fmt_size,
    load_config, save_config, to_path, unique_path,
)
from .compress import already_fits, compress_one, save_part
from .convert import ask_convert_options, convert_one
from .ffmpeg import check_ffmpeg, kill_active
from .media import (
    KIND_NOUN, audio_stream, collect_media, detect_type, file_kind, get_duration, get_media_info, media_lines,
    natural_key, probe_files,
)
from .options import ask_save_preset, ask_settings, ask_trim, describe, last_opts, trim_text
from .progress import UI, Lane
from .prompts import BACK, ask, choose_items, kv, qconfirm, qpath, qselect, qselect_back, qtext, section
from .youtube import ask_youtube_options, download_one, parse_link, youtube_flow


@dataclass
class Source:
    """What was dragged in: local files of one kind, or a YouTube plan."""
    kind: str
    local: list = field(default_factory=list)
    info: dict | None = None                    # ffprobe's answer when it is a single file
    infos: dict = field(default_factory=dict)   # {file: info} for the ones already probed
    clips: dict = field(default_factory=dict)   # {file: recording date} for Handycam clips
    root: Path | None = None
    folder: str | None = None                   # results go into a subfolder with this name
    plan: dict | None = None
    link: dict | None = None
    several: bool = False                       # a folder or several files, even if only one was picked

    @property
    def is_mts(self) -> bool:
        return self.plan is None and bool(self.local) and all(f.suffix.lower() in MTS_EXTS for f in self.local)


@dataclass
class Job:
    """Everything needed to process the files without asking anything more (so failed ones can be retried)."""
    action: str                                 # compress / trim / convert / burn_hq
    source: Source
    items: list
    dest: Path
    opts: dict | None = None                    # compress settings
    trim: tuple | None = None
    convert: dict | None = None
    burn: dict | None = None                    # quality settings for burn_hq
    burn_map: dict = field(default_factory=dict)
    workers: int = 1
    force: bool = False                         # compress files that already fit too


# ──────────────────────────────────────────────────────────────────────────────
# INPUT
# ──────────────────────────────────────────────────────────────────────────────

def split_paths(raw: str) -> list:
    """Dragging several files into the window pastes them as one line: "a.mp4" "b.mp4" ... Split that into paths."""
    raw = raw.strip()
    one = raw.strip("\"'")
    if not raw or os.path.exists(os.path.expanduser(one)) or parse_link(one):
        return [one]
    parts = [a or b for a, b in re.findall(r'"([^"]+)"|(\S+)', raw)]
    if len(parts) > 1 and any(os.path.exists(os.path.expanduser(x)) for x in parts):
        return parts
    return [one]


def _folder_name(p: Path) -> str:
    return re.sub(r'[<>:"/\\|?*]', "_", p.name) or "files"


def pick_kind(found: dict, kind: str | None = None, quiet: bool = False) -> str | None:
    """Which kind of file to work on when a folder holds several. None if the wanted one isn't there."""
    if kind:
        return kind if kind in found else None
    if len(found) == 1:
        return next(iter(found))
    if quiet:
        return max(found, key=lambda k: len(found[k]))
    return ask(qselect("There are different kinds of files. Which ones do you want to process?", choices=[
        questionary.Choice(f"{len(found[k])} {KIND_NOUN[k]}", k) for k in ("video", "image", "audio") if k in found]))


def read_source(parts: list, out_folder: Path, kind: str | None = None, quiet: bool = False) -> Source | None:
    """Turn dragged-in paths into a Source. Prints what's wrong and returns None if there is nothing usable.
    With `quiet` nothing is asked."""
    paths = [to_path(x) for x in parts]
    gone = [p.name or str(p) for p in paths if not os.path.exists(p)]
    if gone:
        console.print(f"[red]Not found:[/red] {escape(', '.join(gone[:5]))}{'...' if len(gone) > 5 else ''}")
        return None

    if len(paths) == 1 and os.path.isfile(paths[0]):
        path = paths[0]
        try:
            info = get_media_info(path)
        except (subprocess.CalledProcessError, ValueError):
            console.print("[red]ffprobe can't read that file, is it really media?[/red]")
            return None
        found = detect_type(info)
        if found == "unknown":
            console.print("[red]No audio/video/image stream found in that file[/red]")
            return None
        kv("Source", escape(path.name))
        for label, text in media_lines(info, path, found):
            kv(label, text)
        return Source(found, [path], info=info, infos={path: info})

    if len(paths) == 1:                             # one folder
        path = paths[0]
        stream = find_avchd_stream(path)            # a camcorder card or a copy of it
        with console.status("[accent.bold]Scanning folder..."):
            if stream:
                found = {"video": sorted((p for p in stream.iterdir() if p.suffix.lower() in MTS_EXTS),
                                         key=lambda p: p.name.lower())}
            else:
                found = collect_media(path, out_folder)
        if not found:
            console.print("[red]No video, photo or audio files found in that folder[/red]")
            return None
        chosen = pick_kind(found, kind, quiet)
        if chosen is None:
            console.print(f"[red]No {KIND_NOUN[kind]} found in that folder[/red]")
            return None
        local, folder = found[chosen], _folder_name(path)
        if stream and folder.upper() in {"VIDEOS", "STREAM", "BDMV", "AVCHD", "PRIVATE"}:
            folder = "handycam"
        kv("Source", escape(str(path)))
        kv("Found", f"{'[bold]AVCHD recording[/], ' if stream else ''}{len(local)} {KIND_NOUN[chosen]}, "
                    f"{fmt_bytes(sum(f.stat().st_size for f in local))}")
        return Source(chosen, local, root=path, folder=folder, several=True)

    files, infos, skipped = [], {}, []              # several files (or folders) dragged in together
    found = {}
    for p in paths:
        files += [f for fs in collect_media(p, out_folder).values() for f in fs] if p.is_dir() else [p]
    with console.status("[accent.bold]Reading files..."):
        for f, i_ in probe_files(files).items():
            k = detect_type(i_) if i_ else "unknown"
            if k == "unknown":
                skipped.append(f.name)
                continue
            if k == "video" and file_kind(f) == "image":
                k = "image"                         # some photos claim to have a duration
            found.setdefault(k, []).append(f)
            infos[f] = i_
    if skipped:
        console.print(f"[yellow]Skipped {len(skipped)} file(s) that can't be read as media: "
                      f"{escape(', '.join(skipped[:4]))}{'...' if len(skipped) > 4 else ''}[/yellow]")
    if not found:
        console.print("[red]No video, photo or audio files in that selection[/red]")
        return None
    chosen = pick_kind(found, kind, quiet)
    if chosen is None:
        console.print(f"[red]No {KIND_NOUN[kind]} in that selection[/red]")
        return None
    local = sorted(found[chosen], key=natural_key)
    parents = {f.parent for f in local}
    root = next(iter(parents)) if len(parents) == 1 else None      # all from one folder: like dragging that folder in
    kv("Source", f"{len(files)} files dragged in")
    kv("Found", f"{len(local)} {KIND_NOUN[chosen]}, {fmt_bytes(sum(f.stat().st_size for f in local))}")
    return Source(chosen, local, infos=infos, root=root, folder=_folder_name(root) if root else None, several=True)


def output_folder(config: dict) -> Path:
    return to_path(str(config.get("output_folder") or DEFAULT_OUTPUT_FOLDER))


def ask_source(config: dict, given: list | None = None) -> Source:
    """Section 1: ask for the input until there is something to work with. `given` is what the program was started with."""
    section("1  Input")
    out_folder = output_folder(config)
    kv("Output", f"{escape(str(out_folder))}  [dim](Enter with nothing typed = change it)[/]")
    while True:
        if given:
            parts, given = given, None
        else:
            parts = split_paths(ask(qpath("Video, photo, audio, folder or YouTube link", default="")).strip())

        if parts == [""]:
            new = ask(qtext("New output folder (Enter = keep current)", default="")).strip().strip("\"'")
            if new:
                p = to_path(new)
                try:
                    p.mkdir(parents=True, exist_ok=True)
                except OSError as e:
                    console.print(f"[red]Cannot use that folder:[/] {escape(str(e))}")
                else:
                    out_folder = p
                    config["output_folder"] = str(p)
                    save_config(config)
                    kv("Output", f"{escape(str(p))}  [green]saved[/]")
            continue

        link = parse_link(parts[0]) if len(parts) == 1 else None
        if link:
            plan = youtube_flow(link)
            if plan is None:
                continue
            return Source("audio" if plan["audio_only"] else "video", plan=plan, link=link, folder=plan["folder"],
                          several=len(plan["entries"]) > 1)
        src = read_source(parts, out_folder)
        if src:
            return src


def read_dates(src: Source) -> None:
    """Handycam clips: read their recording dates, for the pick list and the burn-in."""
    if src.is_mts:
        with console.status("[accent.bold]Reading recording dates..."):
            probed = probe_files([f for f in src.local if f not in src.infos])
            src.infos.update({f: i_ for f, i_ in probed.items() if i_})     # unreadable files are reported later
            src.clips = scan_clips([f for f in src.local if f in src.infos], src.infos)


def pick_files(src: Source) -> None:
    """Bulk: all of them, or only the ones ticked in a list."""
    if src.plan or len(src.local) < 2:
        return
    mts = src.is_mts
    labels = [_label_clip(f, src.clips) if mts else
              f"{f.relative_to(src.root) if src.root else f.name}   {fmt_bytes(f.stat().st_size)}" for f in src.local]
    src.local = [src.local[i] for i in choose_items(labels, "clips" if mts else KIND_NOUN[src.kind])]
    if len(src.local) < len(labels):
        kv("Selected", f"{len(src.local)} of {len(labels)}")


def _label_clip(f: Path, clips: dict) -> str:
    c = clips.get(f)
    when = f"{c['first']:%d-%m-%Y %H:%M:%S}" if c and c["first"] else "no date"
    dur = fmt_duration(c["duration"]) if c else ""
    return f"{f.name:<12} {when:<19} {dur:>7}  {fmt_bytes(f.stat().st_size):>10}"


# ──────────────────────────────────────────────────────────────────────────────
# OPTIONS
# ──────────────────────────────────────────────────────────────────────────────

def make_job(action: str, src: Source, out_folder: Path, **settings) -> Job:
    dest = out_folder / output_category(action, src.plan, src.local)
    if src.folder:
        dest = dest / src.folder
    if src.plan:
        items = [{"n": i, **e} for i, e in enumerate(src.plan["entries"], 1)]
    else:
        items = [{"n": i, "path": f, "title": f.name} for i, f in enumerate(src.local, 1)]
    return Job(action, src, items, dest, **settings)


def single_duration(src: Source) -> float | None:
    """Length of the one video or audio file of this job, None when there are several or it is a photo."""
    if src.kind == "image" or src.several:
        return None
    if src.plan:
        return src.plan.get("duration") or None
    try:
        return get_duration(src.info)
    except RuntimeError:
        return None


def ask_action(src: Source, config: dict) -> tuple:
    """What to do with ordinary files: (action, trim). Trimming is not a job of its own that ends there: right after it
    comes the choice to compress the part or just save it."""
    duration = single_duration(src)
    choices = [questionary.Choice("Compress to a target size", "compress")]
    if duration:
        choices.append(questionary.Choice("Trim it first, then compress it or just save that part", "trim"))
    if src.kind == "video":
        choices.append(questionary.Choice("Convert without re-encoding (lossless, e.g. camcorder MTS to MP4)", "convert"))
    if len(choices) == 1:
        return "compress", None
    while True:
        action = ask(qselect("What do you want to do?", choices=choices))
        if action != "trim":
            return action, None
        last = last_opts(config, src.kind, audio_stream(src.info) is not None)
        trim = ask_trim(duration, None, (src.local[0], src.info), *([last["target"]] if last else []))
        if trim:
            action = qselect_back("What do you want to do with this part?", [
                ("Compress to a target size", "compress"),
                ("Just save it (exact start, very high quality, no size limit)" if src.kind == "video" else
                 "Just save it (without re-encoding)", "trim")])
            if action is not BACK:
                return action, trim


def ask_job(src: Source, config: dict) -> Job | None:
    """Section 2: what to do and how. None when there is nothing left to do."""
    section("2  Options")
    action, burn_map, trim = "compress", {}, None
    if src.is_mts and ask_burn({f: src.clips[f] for f in src.local if f in src.clips}):
        action = ask(qselect("How should it be saved?", choices=[
            questionary.Choice("Keep high quality (no size limit)", "burn_hq"),
            questionary.Choice("Compress to a target size", "compress"),
        ]))
        burn_map = plan_burn([f for f in src.local if f in src.clips], src.clips)
        skipped = [f for f in src.local if f in burn_map and burn_map[f] is None]
        if skipped:
            src.local = [f for f in src.local if f not in skipped]
            console.print(f"[yellow]Skipping {len(skipped)} clip(s) without a recording date[/yellow]")
        if not src.local:
            console.print("[yellow]Nothing left to process[/yellow]")
            return None
    elif src.plan is None:
        action, trim = ask_action(src, config)

    set_ = {"burn_map": burn_map}
    if action == "convert":
        set_["convert"] = ask_convert_options(config)
    elif action == "burn_hq":
        set_["burn"] = ask_burn_quality(config)
    elif action == "trim":
        set_["trim"] = trim
    elif src.plan is None or src.plan["compress"]:
        while True:
            has_audio = bool(src.plan) or src.several or audio_stream(src.info) is not None
            got = ask_settings(src.kind, has_audio, config, can_back=bool(src.plan), duration=single_duration(src),
                               clip=None if src.plan or src.several else (src.local[0], src.info), trim=trim)
            if got is not BACK:
                set_["opts"], set_["trim"] = got
                break
            # back out to this download's own quality/compress questions, not the whole playlist lookup
            yt_opts = ask_youtube_options(src.plan["entries"], src.plan["_heights"], resume=src.plan, can_back=True)
            if yt_opts is BACK:
                plan = youtube_flow(src.link)      # backed past "Download as" too: there's nothing closer, start over
                if plan is None:
                    return None
                src.plan, src.folder, src.several = plan, plan["folder"], len(plan["entries"]) > 1
            else:
                src.plan.update(yt_opts)
            src.kind = "audio" if src.plan["audio_only"] else "video"
            if not src.plan["compress"]:
                break

    job = make_job(action, src, output_folder(config), **set_)
    if job.opts and not src.plan and len(src.local) == 1 and src.local[0] in src.infos:
        f = src.local[0]
        if already_fits(f, src.infos[f], job.opts, burn_map.get(f), job.trim) == "keep":
            console.print(f"[yellow]This file is already under {fmt_size(job.opts['target'])}.[/yellow]")
            if not ask(qconfirm("Compress it anyway? (it won't get bigger)", default=False)):
                return None
            job.force = True
    job.workers = ask_parallel(len(job.items), action, src.plan, config)
    return job


def output_category(job: str, plan: dict | None, local: list) -> str:
    """Which subfolder of the output folder a job's results go into."""
    if plan:
        return "youtube_compressed" if plan["compress"] else "youtube"
    avchd = bool(local) and all(f.suffix.lower() in MTS_EXTS for f in local)     # Handycam clips
    if job == "convert":
        return "avchd_converted" if avchd else "converted"
    if job == "trim":
        return "trimmed"
    if job == "burn_hq":
        return "avchd_datecode"
    return "avchd_compressed" if avchd else "compressed"


def ask_parallel(n: int, job: str, plan: dict | None, config: dict) -> int:
    """How many files to process at once in a batch of n. Returns 1 for the plain one-at-a-time behavior."""
    if n < 2:
        return 1
    cpus = cpu_count()
    if plan:                      # downloads: limited by bandwidth, not CPU; keep it modest either way
        suggested = min(4, n)
    elif job == "convert":        # lossless: a stream copy barely touches the CPU, so this scales further
        suggested = min(8, cpus, n)
    else:                         # compress / burn in date: a real re-encode per file, don't oversubscribe the CPU
        suggested = min(4, max(1, cpus // 2), n)
    if suggested < 2:
        return 1
    noun = "downloads" if plan else "files"
    saved = _int(config.get("parallel"), 1)
    choices = [questionary.Choice("One at a time", 1),
              questionary.Choice(f"{suggested} at a time  (suggested for this computer)", suggested)]
    if saved not in (1, suggested) and 1 < saved <= n:
        choices.append(questionary.Choice(f"{saved} at a time  (last used)", saved))
    choices.append(questionary.Choice("Custom...", "custom"))
    workers = ask(qselect(f"Process how many {noun} at once?", choices=choices,
                          default=saved if any(c.value == saved for c in choices) else 1))
    if workers == "custom":
        cap = min(n, 16)
        workers = int(ask(qtext(f"How many at once? (1-{cap})", default=str(min(suggested, cap)),
                                validate=lambda t: (t.isdigit() and 1 <= int(t) <= cap) or f"Enter 1-{cap}")))
    workers = max(1, min(workers, n))
    config["parallel"] = workers
    save_config(config)
    if workers > 1:
        kv("Parallel", f"{workers} at a time")
    return workers


# ──────────────────────────────────────────────────────────────────────────────
# PROCESSING
# ──────────────────────────────────────────────────────────────────────────────

def print_job(job: Job) -> None:
    plan, c, b = job.source.plan, job.convert, job.burn
    if plan:
        what = "audio only" if plan["audio_only"] else (f"video up to {plan['height']}p" if plan["height"] else "video, best quality")
        kv("Job", f"YouTube download, {what}")
    if job.opts:
        kv("Then" if plan else "Job", f"{'Burn in date and ' if job.burn_map else ''}compress to {describe(job.opts)}")
        if job.trim:
            kv("Trim", trim_text(job.trim))
    elif job.trim:
        kv("Job", "Save the trimmed part")
        kv("Trim", trim_text(job.trim))
    elif c:
        kv("Job", f"Lossless convert to {c['container'].upper()}, "
                  f"audio {'kept' if c['audio'] == 'keep' else 'to AAC'}, verify {'on' if c['verify'] else 'off'}")
    elif b:
        kv("Job", f"Burn in recording date, H.264 MP4, CRF {b['crf']}, {b['preset']}, audio {'kept' if b['audio'] == 'keep' else 'to AAC'}")
    kv("Files", f"{len(job.items)}")
    kv("Output", escape(str(job.dest)))
    console.print()


def process(job: Job) -> tuple:
    """Process every item of the job. Returns (result files, items that failed)."""
    section("3  Processing")
    print_job(job)
    src, plan, opts, dest = job.source, job.source.plan, job.opts, job.dest
    items, workers = job.items, min(job.workers, len(job.items))
    enc_threads = ffmpeg_threads(workers) if workers > 1 else None
    new_folder = not dest.exists()
    dest.mkdir(parents=True, exist_ok=True)

    results, failures, skipped = [], [], []
    lock = threading.Lock()
    tmp_root = Path(tempfile.mkdtemp(dir=dest, prefix=".tmp_download_")) if plan and (opts or not src.several) else None
    t0 = time.perf_counter()
    progress = Progress(
        SpinnerColumn("dots12"),
        TextColumn("{task.description}", table_column=Column(no_wrap=True, overflow="ellipsis", ratio=1)),
        BarColumn(bar_width=26), TaskProgressColumn(), TimeElapsedColumn(), TimeRemainingColumn(),
        console=console, transient=True, expand=True)

    def download(item: dict, lane: Lane) -> Path:
        prefix = f"{item['n']:02d} - " if src.several else ""
        return download_one(item["url"], tmp_root or dest, prefix, plan, lane, lane.name)

    def make(path: Path, info: dict, lane: Lane) -> Path | None:
        """The finished file, or None when it was left alone because it already fits."""
        if job.action == "convert":
            return convert_one(path, dest, job.convert, info, lane)
        if job.action == "trim":
            return save_part(path, dest, info, lane, job.trim)
        if job.action == "burn_hq":
            b = job.burn
            return burn_quality(path, dest, path.stem + "_datecode", info, job.burn_map[path],
                                b["crf"], b["preset"], b["audio"], lane, threads=enc_threads)
        burn = job.burn_map.get(path)
        if not job.force and already_fits(path, info, opts, burn, job.trim) == "keep":
            if not plan:
                return None
            lane.tag("already fits, not re-encoded")
            dst = unique_path(dest, path.stem, path.suffix)
            os.replace(path, dst)
            return dst
        return compress_one(path, dest, opts, info, lane, burn, enc_threads, job.trim)

    def process_item(i: int, item: dict, lane: Lane) -> None:
        lane.begin(i, item["title"])
        t_file = time.perf_counter()
        src_size = None
        try:
            if plan:
                path = download(item, lane)
                if opts is None and tmp_root:       # another video with the same title may already be there
                    dst = unique_path(dest, path.stem, path.suffix)
                    os.replace(path, dst)
                elif opts is None:                  # playlists skip videos that an earlier run already saved
                    dst = path
                else:
                    src_size = path.stat().st_size
                    dst = make(path, get_media_info(path), lane)
                    path.unlink(missing_ok=True)    # keep only the compressed copy
            else:
                path = item["path"]
                src_size = path.stat().st_size
                dst = make(path, src.infos.get(path) or get_media_info(path), lane)
            if dst is None:
                with lock:
                    skipped.append(path)
                lane.skipped(i, item["title"], f"already under {fmt_size(opts['target'])}")
                return
            with lock:
                results.append(dst)
            lane.done(i, item["title"], dst, time.perf_counter() - t_file, src_size)
        except subprocess.CalledProcessError:
            with lock:
                failures.append(item)
            lane.fail(i, item["title"], "Can't read this file (corrupt or not media)", time.perf_counter() - t_file)
        except Exception as e:          # whatever it is, one bad file must not take the rest of the batch with it
            with lock:
                failures.append(item)
            lane.fail(i, item["title"], str(e) or type(e).__name__, time.perf_counter() - t_file)

    try:
        with progress:
            ui = UI(progress, len(items), workers=workers)
            if workers <= 1:
                for i, item in enumerate(items, 1):
                    process_item(i, item, ui.lane())
            else:
                run_parallel(items, workers, ui, process_item)
    finally:
        if tmp_root:
            shutil.rmtree(tmp_root, ignore_errors=True)
        if new_folder:                  # nothing came of it: don't leave an empty folder
            try:
                dest.rmdir()            # only works on an empty one
            except OSError:
                pass

    # ── Result ───────────────────────────────────────────────────────────────
    color = "green" if not failures else "yellow"
    kv("Finished", f"[{color}]{len(results)} of {len(items)} file(s)[/] in {fmt_secs(time.perf_counter() - t0)}"
                   + (f"   [accent]{len(skipped)} skipped[/]" if skipped else "")
                   + (f"   [red]{len(failures)} failed[/]" if failures else ""))
    if results:
        kv("Total size", fmt_bytes(sum(r.stat().st_size for r in results if r.exists())))
        kv("Output", escape(str(dest)))
    if skipped:
        kv("Skipped", "already small enough, the originals are where they were")
    return results, sorted(failures, key=lambda it: it["n"])


def run_parallel(items: list, workers: int, ui: UI, process_item) -> None:
    work = queue.Queue()
    for i, item in enumerate(items, 1):
        work.put((i, item))
    cancel = threading.Event()          # set on Ctrl+C: stop pulling new items once the current one ends

    def run_lane(n: int) -> None:
        lane = ui.lane(n)
        while not cancel.is_set():
            try:
                i, item = work.get_nowait()
            except queue.Empty:
                return
            process_item(i, item, lane)

    lanes = [threading.Thread(target=run_lane, args=(w,), daemon=True) for w in range(workers)]
    for t in lanes:
        t.start()
    try:
        for t in lanes:
            t.join()
    except KeyboardInterrupt:
        cancel.set()                    # no more queued files are picked up
        kill_active()                   # ...and whichever file each lane is mid-encode on is stopped too
        for t in lanes:
            t.join(timeout=5)
        raise


# ──────────────────────────────────────────────────────────────────────────────
# WHAT'S NEXT
# ──────────────────────────────────────────────────────────────────────────────

def finish_menu(job: Job, results: list, failures: list, config: dict) -> bool:
    """After a job: open the folder, copy the result, retry, save a preset. True = do another job, False = quit."""
    default = "retry" if failures else "again"
    while True:
        done = [r for r in results if r.exists()]
        choices = [questionary.Choice("Process something else", "again")]
        if failures:
            choices.append(questionary.Choice(f"Retry the {len(failures)} failed file(s)", "retry"))
        if done:
            choices.append(questionary.Choice("Open the output folder", "open"))
            if desktop.can_copy_files(len(done)):
                choices.append(questionary.Choice("Copy the file, to paste it into a chat" if len(done) == 1
                                                  else f"Copy the {len(done)} files, to paste them into a chat", "copy"))
        if job.opts:
            choices.append(questionary.Choice("Save these settings as a preset", "preset"))
        choices.append(questionary.Choice("Quit", "quit"))
        console.print()
        val = ask(qselect("What's next?", choices=choices, default=default))
        if val in ("again", "quit"):
            return val == "again"
        default = "again"
        if val == "retry":
            job.items = failures
            more, failures = process(job)
            results = results + more
        elif val == "open":
            if not desktop.open_folder(done[0] if len(done) == 1 else job.dest):
                console.print(f"[yellow]Couldn't open it, the folder is {escape(str(job.dest))}[/yellow]")
        elif val == "copy":
            if desktop.copy_files(done):
                kv("Copied", "paste it with Ctrl+V" if os.name == "nt" else "ready to paste")
            else:
                console.print("[yellow]Couldn't copy to the clipboard[/yellow]")
        else:
            ask_save_preset(config, job.source.kind, job.opts)


def print_banner() -> None:
    tree = ("AVCHD\n"
            "[dim]\u2514\u2500\u2500\u2500[/]BDMV\n"
            "    [dim]\u251c\u2500\u2500\u2500[/]CLIPINF\n"
            "    [dim]\u251c\u2500\u2500\u2500[/]PLAYLIST\n"
            "    [dim]\u2514\u2500\u2500\u2500[/]STREAM")
    grid = Table.grid(padding=(0, 2))
    grid.add_column(style="accent.bold", no_wrap=True)
    grid.add_column()
    grid.add_row("Single file", "drag in a video, photo or audio file")
    grid.add_row("Bulk", "drag in a folder or several files (all or pick)")
    grid.add_row("YouTube", "paste a link, playlists too (all or pick)")
    grid.add_row("Handycam", "drag in the whole AVCHD folder to convert,")
    grid.add_row("", "compress or burn in the recording date.")
    grid.add_row("", "It must contain this folder tree:")
    grid.add_row("", tree)
    console.print(Panel(
        Group("[accent.bold]RATECAP[/]",
              "[dim]compress | trim | convert | YouTube | AVCHD date burn-in | bulk[/]",
              "", grid),
        border_style="accent", padding=(0, 2), expand=False))


def interactive(given: list | None = None) -> None:
    """The normal, menu-driven program. `given`: files, folders or a link it was started with."""
    check_ffmpeg()
    print_banner()
    config = load_config()
    while True:
        src = ask_source(config, given)
        given = None
        read_dates(src)
        pick_files(src)
        job = ask_job(src, config)
        if job is None:
            continue
        results, failures = process(job)
        if not finish_menu(job, results, failures, config):
            console.print("[dim]Goodbye![/dim]")
            return
