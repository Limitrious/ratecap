"""The live progress display: one overall bar plus one bar per file being worked on."""
from __future__ import annotations

__lazy_modules__ = ["rich.progress"]

import threading
from pathlib import Path

from rich.markup import escape
from rich.progress import Progress

from .common import fmt_bytes, fmt_secs

YT_TIP = '(YouTube changes often - try: pip install -U "yt-dlp[default]")'

class UI:
    """Coordinates a batch: the overall bar and file counter shared by every lane, plus one lane per
    worker. workers=1 (the default) gives a single lane, used exactly like the old one-bar UI."""

    def __init__(self, progress: Progress, total: int = 1, workers: int = 1):
        self.p, self.total = progress, total
        self.done_n = 0
        self._lock = threading.Lock()
        self._seen = set()
        self.overall = progress.add_task("", total=total) if total > 1 else None
        self.lanes = [Lane(self, progress.add_task("", total=100)) for _ in range(max(1, workers))]
        self._refresh()

    def lane(self, n: int = 0) -> "Lane":
        """The n-th worker's bar. Each concurrent worker must use its own lane; nothing else is shared state."""
        return self.lanes[n % len(self.lanes)]

    def _num(self, i: int) -> str:
        return f"[dim]{i:>{len(str(self.total))}}/{self.total}[/]" if self.total > 1 else ""

    def _refresh(self) -> None:
        if self.overall is not None:
            extra = sum(l._frac for l in self.lanes)
            self.p.update(self.overall, completed=min(self.total, self.done_n + extra),
                          description=f"[bold]Overall[/]  {self.done_n}/{self.total} files")

    def _print(self, text: str) -> None:
        with self._lock:
            self.p.console.print(text)

    def _once(self, key: str, text: str) -> None:
        with self._lock:
            fresh = key not in self._seen
            if fresh:
                self._seen.add(key)
        if fresh:
            self._print(text)

    def _advance(self) -> None:
        with self._lock:
            self.done_n += 1
        self._refresh()


class Lane:
    """One live bar for whichever file this worker currently has. Passed into the compress/convert/burn/
    download functions exactly like the old single UI object: begin/stage/tick/note/once/tag/done/fail/name.
    A lane is only ever touched by the one thread that owns it, so none of its own state needs a lock."""

    def __init__(self, batch: UI, task):
        self.batch, self.task = batch, task
        self.name, self.prefix, self.tags, self._frac = "", "", [], 0.0

    def begin(self, i: int, name: str) -> None:
        self.name = escape(name if len(name) <= 46 else name[:43] + "...")
        self.prefix = f"{i}/{self.batch.total}  " if self.batch.total > 1 else ""
        self.tags, self._frac = [], 0.0
        self.stage("starting")

    def stage(self, text: str) -> None:
        self.batch.p.update(self.task, description=f"{self.prefix}{self.name}  [dim]{text}[/]", completed=0)

    def tick(self, frac: float) -> None:
        self._frac = max(0.0, min(1.0, frac))
        self.batch.p.update(self.task, completed=self._frac * 100)
        self.batch._refresh()

    def note(self, text: str) -> None:
        self.batch._print(text)

    def once(self, key: str, text: str) -> None:
        self.batch._once(key, text)

    def tag(self, text: str) -> None:
        if text and text not in self.tags:
            self.tags.append(text)

    def done(self, i: int, name: str, dst: Path | None, secs: float, src_size: int | None = None) -> None:
        size = f"  {fmt_bytes(dst.stat().st_size):>10}" if dst and dst.exists() else ""
        if size and src_size:
            size = f"  [dim]{fmt_bytes(src_size):>10} \u2192[/]{size[1:]}"
        tags = f"  [dim]({', '.join(self.tags)})[/]" if self.tags else ""
        lead = f"{self.batch._num(i)}  " if self.batch.total > 1 else ""
        self.batch._print(f"[green]\u2713[/] {lead}{escape(name)}  [green]done in {fmt_secs(secs)}[/]{size}{tags}")
        self._frac = 0.0
        self.batch._advance()

    def skipped(self, i: int, name: str, reason: str) -> None:
        lead = f"{self.batch._num(i)}  " if self.batch.total > 1 else ""
        self.batch._print(f"[accent]-[/] {lead}{escape(name)}  [accent]skipped[/]  [dim]{escape(reason)}[/]")
        self._frac = 0.0
        self.batch._advance()

    def fail(self, i: int, name: str, reason: str, secs: float) -> None:
        lines = reason.strip().splitlines() or ["failed"]
        # ffmpeg says what went wrong last, yt-dlp says it first (a tip follows)
        text = escape(lines[0][:200]) + f"\n      [dim]{escape(YT_TIP)}[/]" if lines[-1] == YT_TIP else escape(lines[-1][:200])
        lead = f"{self.batch._num(i)}  " if self.batch.total > 1 else ""
        self.batch._print(f"[red]\u2717[/] {lead}{escape(name)}  [red]failed after {fmt_secs(secs)}[/]\n"
                          f"      {text}")
        self._frac = 0.0
        self.batch._advance()
