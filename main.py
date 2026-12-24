# ratecap - compress video / audio / image to a target file size
# Uses FFmpeg + nice console GUI
#
# REQUIREMENTS:
#   pip install -r requirements.txt
#   FFmpeg & ffprobe in PATH (https://www.gyan.dev/ffmpeg/builds/ - full build recommended)
#
# The code is in the ratecap folder, start with app.py. Try `python main.py --help` for the command line options.
#
# About `__lazy_modules__` at the top of those files (Python 3.15+, PEP 810): the modules in it load on first use
# instead of at startup. On older Pythons it is just an unused list and everything imports normally, so the script runs
# everywhere (a literal `lazy import` would be a SyntaxError <3.15).

import sys

from ratecap.cli import main

if __name__ == "__main__":
    sys.exit(main())
