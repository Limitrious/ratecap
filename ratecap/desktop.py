"""Small jobs for the operating system: open a folder, put files on the clipboard, the Send to menu."""
from __future__ import annotations

__lazy_modules__ = ["shutil"]

import os
import shutil
import subprocess
import sys
from pathlib import Path

from .common import BASE_DIR


def _powershell(script: str, **env) -> bool:
    """Run a PowerShell script. Paths go in as environment variables, so nothing in a file name is taken as code."""
    try:
        r = subprocess.run(["powershell", "-NoProfile", "-NonInteractive", "-STA", "-Command", script],
                           env={**os.environ, **env}, capture_output=True, timeout=30)
        return r.returncode == 0
    except (OSError, subprocess.SubprocessError):
        return False


def open_folder(path: Path) -> bool:
    """Show a folder, or a file selected in its folder, in the file manager."""
    folder = path if path.is_dir() else path.parent
    try:
        if os.name == "nt":
            if path.is_dir():
                os.startfile(path)
            else:
                subprocess.Popen(f'explorer /select,"{path}"')      # explorer wants exactly this quoting
        elif sys.platform == "darwin":
            subprocess.Popen(["open", *([] if path.is_dir() else ["-R"]), str(path)])
        else:
            subprocess.Popen(["xdg-open", str(folder)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return True
    except OSError:
        return False


def beside_active_window(w: int) -> tuple | None:
    """Windows: where a new window of width `w` fits next to the one in use, or else in the top right corner of its screen."""
    if os.name != "nt":
        return None
    try:
        import ctypes
        from ctypes import wintypes

        class MonitorInfo(ctypes.Structure):
            _fields_ = [("size", wintypes.DWORD), ("screen", wintypes.RECT), ("work", wintypes.RECT), ("flags", wintypes.DWORD)]

        user32 = ctypes.WinDLL("user32")
        user32.GetForegroundWindow.restype = user32.MonitorFromWindow.restype = ctypes.c_void_p
        window, monitor = ctypes.c_void_p(user32.GetForegroundWindow()), MonitorInfo()
        rect, monitor.size = wintypes.RECT(), ctypes.sizeof(MonitorInfo)
        if not user32.GetWindowRect(window, ctypes.byref(rect)) or not user32.GetMonitorInfoW(
                ctypes.c_void_p(user32.MonitorFromWindow(window, 2)), ctypes.byref(monitor)):
            return None
        return spot_beside((rect.left, rect.top, rect.right), (monitor.work.left, monitor.work.top, monitor.work.right), w)
    except (OSError, AttributeError):
        return None


def spot_beside(window: tuple, screen: tuple, w: int) -> tuple:
    """(left, top) for a window of width `w`; the other two are given as (left, top, right)."""
    title_bar = 40
    top = max(window[1], screen[1]) + title_bar
    if window[2] + w <= screen[2]:
        return window[2], top
    if window[0] - w >= screen[0]:
        return window[0] - w, top
    return max(screen[0], screen[2] - w), screen[1] + title_bar


def can_copy_files(count: int) -> bool:
    if os.name == "nt":
        return True
    if sys.platform == "darwin":
        return count == 1
    return bool(shutil.which("wl-copy") if os.environ.get("WAYLAND_DISPLAY") else
                shutil.which("xclip") if os.environ.get("DISPLAY") else None)


def copy_files(paths: list) -> bool:
    """Put the files themselves on the clipboard, the same as pressing Ctrl+C on them in the file manager."""
    if os.name == "nt":
        return _powershell("$ErrorActionPreference = 'Stop'; Set-Clipboard -LiteralPath ($env:RATECAP_FILES -split '\\|')",
                           RATECAP_FILES="|".join(map(str, paths)))         # a Windows file name can't contain |
    try:
        if sys.platform == "darwin":
            return subprocess.run(["osascript", "-e", "on run argv", "-e", "set the clipboard to (POSIX file (item 1 of argv))",
                                   "-e", "end run", str(paths[0])], capture_output=True, timeout=30).returncode == 0
        uris = "\r\n".join(Path(p).as_uri() for p in paths) + "\r\n"
        cmd = ["wl-copy", "--type", "text/uri-list"] if os.environ.get("WAYLAND_DISPLAY") else \
              ["xclip", "-selection", "clipboard", "-t", "text/uri-list"]
        return subprocess.run(cmd, input=uris.encode(), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                              timeout=30).returncode == 0
    except (OSError, subprocess.SubprocessError):
        return False


def add_to_send_to() -> str | None:
    """Windows: a "ratecap" entry in the right-click Send to menu. Returns the shortcut's path, None if it failed.
    It is a shortcut and not a .cmd file, because those trip over names with & or % in them."""
    if os.name != "nt" or not os.environ.get("APPDATA"):
        return None
    link = Path(os.environ["APPDATA"], "Microsoft", "Windows", "SendTo", "ratecap.lnk")
    ok = _powershell("$ErrorActionPreference = 'Stop'; "
                     "$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:RATECAP_LINK); "
                     "$s.TargetPath = $env:RATECAP_PYTHON; $s.Arguments = '\"' + $env:RATECAP_MAIN + '\"'; "
                     "$s.WorkingDirectory = $env:RATECAP_DIR; $s.Save()",
                     RATECAP_LINK=str(link), RATECAP_PYTHON=sys.executable, RATECAP_MAIN=str(BASE_DIR / "main.py"),
                     RATECAP_DIR=str(BASE_DIR))
    return str(link) if ok and link.exists() else None
