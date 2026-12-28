# ratecap

A simple, offline, FFmpeg-based tool with a console interface. Fit video, audio and images into a target file size, convert video without re-encoding, download from YouTube, and process Sony Handycam (AVCHD) footage in bulk, including burning the recording date and time into the picture.

## Features

* Compress video, audio and images to a target file size, from a few KB up
* Presets, your own saved presets, and "Same as last time", so most jobs take two or three menus
* Trim a video or audio file before compressing it, on a timeline with a picture and playback with sound
* Small files never grow: files that already fit are skipped, and re-encoding never aims above the original size
* HDR videos are converted to normal color, so they look right everywhere
* Lossless converter: re-wrap video into MP4 or MKV with no re-encoding, with optional verification
* YouTube download: video or audio, quality choice, optional compress right after
* Playlists: download all videos or pick specific ones
* Bulk mode for videos, photos and audio: drag in a folder or several files and process them all, or pick specific ones
* Parallel processing: do several files at once on bulk jobs, with a CPU-aware suggestion
* Any question can be undone: go back to the previous one instead of restarting the program
* Range-select in pick lists: Shift+Up/Down selects everything the cursor passes over
* Sony Handycam (AVCHD) support: lossless convert, compress, and burn in the recording date and time in the camera's own style
* A compact technical summary of the file you drag in (codec, resolution, frame rate, bitrate, audio, size)
* Optional 2-pass encoding (CPU only, higher accuracy)
* Optional GPU encoding for H.264, HEVC and AV1 on NVIDIA, AMD and Intel (faster but less precise)
* When it's done: open the folder, copy the file to paste it into a chat, or retry the ones that failed
* Drop files on the script's icon, use "Send to", or run it as a command without any questions
* Frame rate control: keep original, a fixed rate (60, 59.94, 50, 30, 29.97, 25, 24, 23.976) or adaptive
* Resolution control: automatic, keep original, or 2160p, 1440p, 1080p, 720p, 480p and 360p
* Sound control: keep it, even out the volume, or mute the video
* Transparent images stay transparent in every image format
* Compression levels: fastest / fast / normal / maximum
* Saturation adjustment (0-200%) for video and images
* Per-file progress with the time each file took and its size before and after, plus an overall bar with ETA in bulk jobs
* Output is always at or under the target size
* Remembers: output folder and your last settings
* Never overwrites files (adds _1, _2, ... when needed) and never touches the originals
* 100% local, no internet needed except for YouTube downloads

## Requirements

* Python 3.9 or newer. **Python 3.15.2 is recommended**: it supports lazy imports, so ratecap starts noticeably faster.
* FFmpeg & ffprobe (add to PATH). Playing a part while trimming also uses ffplay, which comes with the builds below

  * Download full build: [https://www.gyan.dev/ffmpeg/builds/](https://www.gyan.dev/ffmpeg/builds/)
  * or run in PowerShell:

    ```bash
    winget install -e --id Gyan.FFmpeg --exact
    ```
* A JavaScript runtime for YouTube downloads (only needed for the YouTube feature)

  * [Deno](https://deno.com) is recommended; yt-dlp uses it automatically
  * Node.js or Bun also work if already installed
* Python packages:

  ```bash
  pip install -r requirements.txt
  ```

## Installation

1. Make sure FFmpeg is in your system PATH
2. Download or clone this repository:

   ```bash
   git clone https://github.com/Limitrious/ratecap
   cd ratecap
   ```
3. Install dependencies:

   ```bash
   pip install -r requirements.txt
   ```
4. Run:

   ```bash
   python main.py
   ```

## How to use

Run it and drag something into the window at the first prompt.

| Drag in | What you can do |
| --- | --- |
| A video, audio file or image | Compress it to a target size, or convert a video without re-encoding |
| A folder, or several files selected together | The same, in bulk: all files or only the ones you pick. If there are videos, photos and audio in it, you choose which kind |
| A YouTube link | Download video or audio, optionally compress it. Playlists: all videos or only the ones you pick |
| The AVCHD folder from a Handycam | Lossless convert, compress, or burn in the recording date and time |

For Handycam footage, drag in the whole `AVCHD` folder. It must contain this folder tree:

```
AVCHD
└───BDMV
    ├───CLIPINF
    ├───PLAYLIST
    └───STREAM
```

The clips are read from `STREAM`. Anything else on the card (like `DCIM` photos) is ignored. You can also copy the `AVCHD` folder from the card to your PC first, any location works.

Press Enter with nothing typed at the first prompt to change the output folder.

**Changed your mind partway through a question?** Most menus have a `<< Back` option at the bottom (or
type `b`/`back` at a text prompt) that returns to the previous question instead of forcing you to Ctrl+C
and start over. Going back only works within the current group of questions (for example size → format
→ level → ... for a compress job); it can't reach back into an earlier section like re-picking the
input file.

**Picking specific files or clips from a list?** Space selects one, Shift+Up/Down drag-selects a range
(like holding Shift and clicking in a file manager), starting from the last item you pressed Space on, or
from the cursor if you haven't used Space yet. `a` toggles everything, `i` inverts the selection,
and Escape goes back to the "all or pick specific ones" question.

### Other ways to start it

* **Drop files on `main.py`** in Explorer. ratecap opens with them already picked.
* **Right-click > Send to > ratecap** (Windows). Run `python main.py --add-to-send-to` once to add it. To remove it, type `shell:sendto` in Explorer's address bar and delete the shortcut. If you move the ratecap folder, run the command again.
* **As a command**, without any questions:

  ```bash
  python main.py clip.mp4 --size 25
  python main.py clip.mp4 --size 10 --start 0:15 --end 0:45 --saturation 130
  python main.py clip.mp4 --size 10 --resolution 720p --sound mute
  python main.py photos/ --kind image --size 500KB --format webp --jobs 4
  python main.py clip.mp4 --preset "Balanced"
  python main.py clip.mp4 --last
  python main.py 00001.MTS --convert mp4
  ```

  `python main.py --help` lists everything. YouTube links and the date burn-in need the menus.

## Output folders

Results are sorted by what was done to the file, inside one `output` folder next to the script. A folder is only created when it is used.

| Folder | What goes in it |
| --- | --- |
| `compressed` | Files compressed to a target size |
| `converted` | Files converted without re-encoding |
| `trimmed` | Parts saved with **Just save it** |
| `youtube` | YouTube downloads saved as they are |
| `youtube_compressed` | YouTube downloads that were compressed |
| `avchd_converted` | Handycam clips converted without re-encoding |
| `avchd_datecode` | Handycam clips with the date burned in (high quality) |
| `avchd_compressed` | Handycam clips compressed to a target size, with or without the date |

When the input is a folder or a YouTube playlist, the results go into a subfolder named after it, such as `avchd_converted/handycam/`. Changing the output folder at the first prompt changes where the `output` folder itself lives. The setting is saved in `config.json`.

## Compress

1. Drag in a video, audio file or image, or a folder of them
2. Pick the settings:
   * **Same as last time**: what you used last for this kind of file
   * **A preset**: Quick share, Balanced, High quality, Space saver and so on, or one you saved yourself
   * **Choose the settings myself**: target size, format, compression level, encoder (CPU or GPU), 2-pass, resolution, frame rate, saturation and sound. Your last answers are already selected
3. For a bulk job: how many files to process at once (see [Parallel processing](#parallel-processing))

A custom size can be `1.5`, `500 KB` or `25 MB`. A number without a unit is MiB.

**Trimming.** For a single video or audio file, choose **Trim it first**, either right after dragging it in or later in the settings menu. Then pick what to do with the part: compress it, where a shorter clip gets more quality in the same size, or just save it. Saving encodes video again in very high quality (H.264 MP4) so that it starts on exactly the frame you picked, and the file can come out larger than the original. Sound files are saved without re-encoding. You get a timeline with the picture at the cursor, and all the keys are listed below it:

| Key | What it does |
| --- | --- |
| `←` `→` | Move 1 second, or 10 with Shift |
| `,` `.` | Move one frame |
| `0`-`9` | Type a time to go to, like `1:02.5`, then Enter |
| `I` / `O` | Start here / end here |
| `P` | Play the part you're keeping, with sound, in a small window. It repeats until you press `P` again |
| `[` / `]` | Play only its first or last 2 seconds |
| Enter / Esc | Done / back without changes |

While you move, the picture is a rougher preview, and it turns sharp when you stop. This doesn't affect the saved video. In the player window, Space pauses and `Q` closes it. The picture in the terminal is sharp in Windows Terminal 1.22 or newer and in other terminals that support sixel. Elsewhere it's made of colored blocks. For a YouTube link you type the start and end instead, because the video isn't downloaded yet.

**Resolution.** *Automatic* shrinks the picture only as far as the target size needs. If you pick 720p, you get 720p at any target size, so with a small target it may look blocky, and you're told when that is likely. The number is the short side, so upright phone videos work the same way. A video is never made larger than it was.

**Sound.** *Even out the volume* makes quiet parts louder and loud parts softer, and brings the whole file to a normal loudness. *Mute* leaves the sound out, so the picture gets that space. If only the sound has to change and the file already fits, the picture is copied without re-encoding.

**Transparent images.** JPEG can't be transparent, so with PNG/JPEG a transparent image stays a PNG and is made smaller (fewer pixels) until it fits. WebP and AVIF usually fit it at full size.

**Files that already fit.** In a bulk job, a file that is already under the target and in the chosen format is skipped and stays where it is. For a single file you're asked first. If only the container is different (for example an MKV with H.264 and AAC going to MP4), it is copied into the new one without re-encoding. When a video has to be re-encoded anyway, for example to change the saturation, it aims for the original size at most.

**Your own presets.** When a compress job is done, choose **Save these settings as a preset**. It shows up in the settings menu from then on, where you can also delete it.

Output formats depend on the input. Video: MP4 (H.264), HEVC MP4 (H.265), WebM, AV1 MKV, or audio only (MP3, M4A, OGG). Audio: MP3, M4A, OGG. Images: PNG/JPEG (PNG if it fits, otherwise JPEG), WebP, AVIF. Video inputs include MTS / M2TS (AVCHD), MP4, MOV, MKV, AVI, MPG, WMV, WebM, 3GP, FLV and MXF. Bulk jobs also take PNG, JPEG, WebP, AVIF, BMP and TIFF photos, and MP3, M4A, AAC, OGG, Opus, FLAC, WAV, WMA, AIFF and AC-3 audio.

## Parallel processing

For a bulk job (a folder, several dragged-in files, or a YouTube playlist), you're asked how many files
to do at once instead of one at a time.

* The suggested number depends on the job and this computer's CPU: lossless convert barely touches the
  CPU so it scales furthest, a real re-encode (compress or burn in the date) is capped to avoid
  oversubscribing the CPU, and YouTube downloads get a modest fixed suggestion since they're limited by
  your connection rather than the CPU.
* Each concurrent ffmpeg is given a share of the CPU's threads, so running several at once doesn't make
  each one fight the others for the same cores.
* Finished files are printed as they complete, in whatever order that happens to be, alongside an
  overall bar with an ETA for the batch.
* Ctrl+C stops the whole batch: it kills whichever file(s) are mid-encode and abandons anything still
  queued, rather than quietly working through the rest.
* Your choice is remembered and already selected the next time a similar batch comes up.

## Convert without re-encoding

For footage that needs a friendlier container, such as camcorder `.MTS` files. The video is copied as is, so there is no quality loss and it finishes in seconds.

1. Choose **Convert without re-encoding** after picking a file or folder
2. Choose the container
   * **MP4**: plays almost everywhere
   * **MKV**: keeps every stream exactly as recorded
3. Choose the audio handling (MP4 only)
   * Keep the original audio (lossless)
   * Convert to AAC 256 kbps for devices that don't play AC-3
4. Choose whether to verify each file. Verification decodes the original and the result and compares them, so it takes longer but proves nothing changed.

What happens to the streams:

* Video is copied, including interlacing. Nothing is deinterlaced or re-encoded.
* AC-3, AAC, MP3 and other MP4-compatible audio is copied as is.
* LPCM audio (used by some Sony models) is stored losslessly as ALAC in MP4 or FLAC in MKV.
* A Handycam's on-screen date track (a picture subtitle) is kept when converting to MKV. MP4 cannot hold it, so you get a note; use the date burn-in below to keep the date visible in an MP4.
* Text subtitles from an MP4 are kept when converting to MKV, saved as SRT. Converting to MP4 leaves subtitles out, and you get a note.
* If a file holds something MP4 can't carry cleanly (for example MPEG-2 video), that file is written as MKV instead and you get a note.
* The output file keeps the original's date, and `creation_time` is filled in when the original has none.

## YouTube download

Paste a YouTube link at the first prompt instead of a file path.

1. If the link contains a playlist, you get a warning with the number of videos and a confirm (default: no)
   * **No**: the playlist part is removed from the link and only that video is downloaded
   * **Yes**: choose **all videos** or **pick specific videos** from a list (a second confirm appears above 50 videos)
   * Links that are a playlist only (no single video in them) go back to the input prompt on No
2. Choose **Video** or **Audio only**
3. Choose quality
   * Video: best available or a resolution cap (1080p, 720p, ...)
   * Audio: best, up to 128 kbps, or up to 64 kbps
4. Choose whether to compress it afterwards
   * **No**: saved to the output folder (video as MP4, audio as M4A)
   * **Yes**: the usual settings menu follows (with trimming, for a single video), only the compressed file is kept

A video that fails (private, deleted, region-locked) is skipped and the rest continue.

If you already have a file with the same title, a single video is saved next to it with `_1` added. Playlists saved without compressing skip videos that are already in the folder, so you can run the same playlist again to retry the ones that failed. Pick the same videos as before, because the numbers in the file names depend on it. To get another quality, move or delete the old files first.

## Burn the recording date into the video (Handycam)

Sony Handycams show the recording date and time on the camera screen (Data Code), but most players on a PC don't. This feature draws it permanently into the picture so it shows in any player.

It recreates the camera's on-screen look: two right-aligned lines, date over time, in the lower right of the picture, medium-weight white digits with a thin black outline. Size, spacing and position were measured from a capture of a real Handycam's playback.

![AVCHD sample](docs/images/avchd-sample.jpeg)

> I couldn't find the exact font Sony uses, so I couldn't mimic it 100% accurately. The digits are drawn with Arial, thickened slightly to match the camera's weight. It is close enough, but not identical.

Where the date comes from: the clip itself. Every `.MTS` carries Sony MDPM metadata in the video stream (a new stamp about every half second). The `.CPI` and `.MPL` files are not needed, and file dates from Windows are never assumed to be the recording date.

1. Drag in the whole `AVCHD` folder (or a single `.MTS`)
2. If there are several clips, choose all of them or pick specific ones (the list shows each clip's recording date)
3. Choose **Yes** at "Burn the recording date and time into the video?"
4. Choose how to save it
   * **Keep high quality**: H.264 MP4 at the original resolution and frame rate with all audio kept. Quality from high (default) to lossless.
   * **Compress to a target size**: the usual size, format and level options, with the date burned in

If a clip has no recording date, you are told and asked what to do: use the file's modified date (this is when the recording ended, so it may be off), type the start date and time yourself (for a single clip), or skip it. A date is never made up silently.

Notes:

* Burning text in needs a re-encode. Your original files are never changed.
* Interlaced footage is deinterlaced at the same frame rate (29.97i becomes 29.97p, 50i becomes 25p).
* The date rolls over correctly when a clip crosses midnight.
* The output file keeps the recording's file date.

## Demos

**Compress a video to a target size**

![Compress](docs/images/compress.png)

**Presets and your last settings**

![Settings menu](docs/images/settings.png)

**Trim on a timeline**

![Trim screen](docs/images/trim.png)

**Pick specific files from a folder**

![Pick list](docs/images/bulk_pick.png)

**Several files at once**

![Bulk progress](docs/images/bulk_progress.png)

**Convert without re-encoding**

![Convert](docs/images/convert.png)

**Handycam: burn in the recording date**

![AVCHD](docs/images/avchd.png)

The clips in these pictures are made from [Big Buck Bunny](https://peach.blender.org), (c) Blender Foundation, [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/).

## Notes

* CPU encoding gives the most accurate file size
* GPU encoding is single-pass, faster but less precise. Only GPU encoders that really work on your computer are offered. If one fails on a file, that file is done on the CPU
* The audio of a compressed video gets up to 256 kbps (AAC) or 192 kbps (Opus) when the target leaves room for it
* Converting HDR needs an ffmpeg with the zscale filter. The full build linked above has it
* 2-pass encoding is only effective on CPU encoders
* Adaptive frame rate halves the frame rate (60 to 30, 59.94 to 29.97, 50 to 25) only when that lets the video keep noticeably more resolution, and never goes below 24 fps
* A fixed frame rate above the source rate is ignored, frames are never duplicated to fake a higher rate
* Very short or already small files may not match the exact target size
* Targets too small for the video's length are rejected, and if the size can't be reached you get a warning
* Audio-only files ignore saturation
* Transparency in an AVIF you drag in is only read by FFmpeg 8 or newer
* YouTube changes often. If downloads fail, update yt-dlp: `pip install -U "yt-dlp[default]"`
* Live streams are not supported
* Only YouTube links are recognized (youtube.com, music.youtube.com, youtu.be)

## Contributing, bug reports and suggestions

Feel free to make improvements. I left some notes inside the source code, so have a look there first. `main.py` only starts the program, the code is in the `ratecap` folder:

| File | What's in it |
| --- | --- |
| `app.py` | One job from start to finish: input, options, processing, what's next |
| `cli.py` | Command line options |
| `compress.py` | Fitting video, audio and images into a size |
| `options.py` | The settings menu, presets |
| `trim.py` | The trim screen: timeline, pictures, playing |
| `convert.py` | Convert without re-encoding, and verification |
| `avchd.py` | Handycam recording dates and the burn-in |
| `youtube.py` | Links and downloads |
| `media.py`, `ffmpeg.py` | Reading files with ffprobe, running ffmpeg, finding GPU encoders |
| `prompts.py`, `progress.py`, `desktop.py`, `common.py` | Menus, progress bars, clipboard and folders, small helpers |

There are automatic tests that make their own tiny clips. Run them before sending a change (about a minute):

```bash
pip install -r requirements-dev.txt
python -m pytest
```

Bug reports and suggestions are welcome at [github.com/Limitrious/ratecap/issues](https://github.com/Limitrious/ratecap/issues).

**Have a different Handycam or camcorder model?** If you want the same date burn-in with the same style of timestamp as your own camera's video playback, open an issue and post a clear picture of how it should look, preferably with the font (its name or a sample of it). The layout lives in the `DC_*` constants at the top of `ratecap/avchd.py`.

And if you know a simple, lightweight, command-line-style way to make the interface better, I'd love to hear it.

## Special thanks

Thanks to [Hlebka](https://github.com/Hlebka), who reviewed the early code, found real bugs and fixed them in [pull request #1](https://github.com/Limitrious/ratecap/pull/1). Several of the changes in ratecap came straight from that review.

## Why I made this

I originally built this only to compress video. I was fed up with video compression programs: they need too many clicks and have too many options I barely care about. All I need is my CS2 highlights at 25 MB so I can send them to my friends' Facebook Messenger group chat, but everything felt overcomplicated, and some tools don't even have a saturation option. (I use [VibranceGUI](https://vibrancegui.com/) to get that high saturation look without joining third-party lobbies full of cheaters, so saturation matters to me.) Eventually I found a website that did what I wanted, [autocompressor.net](https://autocompressor.net/), but it was slow and had some pay-to-use options. So, out of boredom and to make my everyday life a bit easier, I made this program.

Then I wanted to convert things like WebP to PNG, which seemed simple enough, so I added it.

Then came the YouTube downloader. Websites like [cobalt.tools](https://cobalt.tools/) exist, but they dropped YouTube support, so I had to find another solution. I found [Stacher](https://stacher.io/) and it was pretty good, but I'm too lazy to keep up with updating it and waiting 10 to 15 seconds every time it updates, so I added YouTube downloading to this program too.

Right when I finished the YouTube part and was about to publish on GitHub, I was honestly surprised by [Hlebka's pull request](https://github.com/Limitrious/ratecap/pull/1). I never imagined someone would care about my little repo. I only post stuff on GitHub so my free-time programs don't get wiped every time I reset Windows. He pointed out some silly bugs and fixed them, and I really appreciate it. Thank you, [Hlebka](https://github.com/Hlebka)! After seeing his fix I implemented most of it in my code, and I renamed the repo from "compressor" to "ratecap".

Then I looked at my old Sony Handycam HDR-PJ760V lying on my table, turned it on and watched the videos I recorded on it. I tried to import them to my computer and the files were `.MTS`. A quick search told me that's an old Sony AVCHD recording format. I tried to convert them to MP4, searched for websites and tools, and nothing satisfied me: they were either super slow with file size limits, or super complicated. So again, I decided to build AVCHD conversion into this program.

After that, while checking the AVCHD videos on my Handycam and on my PC to see if the files turned out okay, I noticed the little timestamp (date code, whatever it's called) on the camera that is missing on the PC. I wanted that detail on my converted videos, so I searched Reddit and Google and asked people on Discord, but I couldn't find a program that does it. There's similar stuff, but only for old VHS camcorders. So again, I added that function to this program.

With all those features added, the old UI looked so messy it honestly angered me, so I changed it. I'm still not satisfied with some aspects of the new UI and I don't know how to fix them. I really like the command-line style because it's simple and doesn't feel heavy compared to graphical interfaces, or maybe I just haven't found a framework I like: most of them look too old, outdated, rigid, boring or generic. So I'd be really grateful if you can help me build or find something simple, technical, lightweight and compact that doesn't need too many clicks. But I guess I'm too picky, or I simply have bad taste.

## License

MIT, feel free to modify and use

Made in Hanoi, 2026