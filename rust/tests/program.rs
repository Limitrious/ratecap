//! Runs the finished program on tiny generated clips, the way a person would from the command line.
//! Needs an ffmpeg with libx264, libx265, libsvtav1, libvpx and libaom.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use serde_json::Value;

fn ff(args: &[&str], out: &Path) {
    let r = Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]).args(args).arg(out).output().unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
}

/// The folder with the test clips, made once.
fn clips() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let path = |name: &str| at(name).to_string_lossy().into_owned();
        let x264 = ["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"];
        let lavfi = |graph: &'static str| ["-f", "lavfi", "-i", graph];
        let sine = lavfi("sine=f=440:d=3");
        let noisy = lavfi("testsrc2=s=640x360:r=30:d=3,noise=alls=25:allf=t");
        ff(&[&noisy[..], &sine, &x264, &["-crf", "18", "-c:a", "aac", "-ac", "2"]].concat(), &at("big.mp4"));
        ff(&[&lavfi("testsrc2=s=640x360:r=30:d=3")[..], &sine, &x264, &["-crf", "35", "-c:a", "aac"]].concat(), &at("small.mp4"));
        ff(&["-i", &path("small.mp4"), "-c", "copy"], &at("small.mkv"));
        ff(&["-display_rotation", "90", "-i", &path("big.mp4"), "-c", "copy"], &at("phone.mp4"));
        ff(&[&lavfi("testsrc2=s=320x180:r=25:d=2,format=yuv420p10le")[..], &["-c:v", "libx265", "-x265-params",
             "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:log-level=error", "-color_primaries", "bt2020", "-color_trc",
             "smpte2084", "-colorspace", "bt2020nc"]].concat(), &at("hdr.mp4"));
        ff(&[&lavfi("sine=f=300:d=12:r=44100,volume='if(between(t,4,8),7,0.6)':eval=frame")[..], &["-ac", "2"]].concat(), &at("uneven.wav"));
        ff(&[&lavfi("testsrc2=s=1600x1200,noise=alls=60")[..], &["-frames:v", "1"]].concat(), &at("photo.png"));
        let start = std::fs::read(at("big.mp4")).unwrap();
        std::fs::write(at("broken.mp4"), &start[..20_000]).unwrap();
        dir
    }).path()
}

struct Run {
    home: tempfile::TempDir,
    code: i32,
    text: String,
}

impl Run {
    fn files(&self) -> Vec<PathBuf> {
        let (mut files, mut todo) = (Vec::new(), vec![self.home.path().join("output")]);
        while let Some(dir) = todo.pop() {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.path().is_dir() { todo.push(e.path()) } else { files.push(e.path()) }
            }
        }
        files.sort();
        files
    }

    fn only(&self) -> PathBuf {
        let files = self.files();
        assert!(self.code == 0 && files.len() == 1, "exit code {}, {files:?}\n{}", self.code, self.text);
        files[0].clone()
    }
}

fn ratecap(args: &[&str]) -> Run {
    let home = tempfile::tempdir().unwrap();
    let Output { status, stdout, stderr } = Command::new(env!("CARGO_BIN_EXE_ratecap")).args(args).current_dir(clips())
        .env("RATECAP_HOME", home.path()).output().unwrap();
    let text = String::from_utf8_lossy(&stdout).into_owned() + &String::from_utf8_lossy(&stderr);
    Run { home, code: status.code().unwrap_or(-1), text }
}

fn stream(path: &Path, kind: &str) -> Value {
    let r = Command::new("ffprobe").args(["-v", "error", "-of", "json", "-show_streams"]).arg(path).output().unwrap();
    let info: Value = serde_json::from_slice(&r.stdout).unwrap();
    info["streams"].as_array().unwrap().iter().find(|s| s["codec_type"] == kind).cloned().unwrap_or(Value::Null)
}

fn size(path: &Path) -> u64 {
    path.metadata().unwrap().len()
}

#[test]
fn every_video_format_fits_the_target() {
    for (format, codec) in [("mp4", "h264"), ("hevc", "hevc"), ("webm", "vp9"), ("av1", "av1")] {
        let r = ratecap(&["big.mp4", "--size", "400KB", "--format", format, "--level", "fastest"]);
        let out = r.only();
        assert_eq!(stream(&out, "video")["codec_name"], codec);
        assert!((200_000..=400_000).contains(&size(&out)), "{format}: {}", size(&out));
    }
}

#[test]
fn sound_resolution_and_frame_rate() {
    let out = ratecap(&["big.mp4", "--size", "300KB", "--level", "fastest", "--resolution", "240p", "--fps", "15", "--sound", "mute"]);
    let v = stream(&out.only(), "video");
    assert_eq!((&v["width"], &v["height"], &v["avg_frame_rate"]), (&426.into(), &240.into(), &"15/1".into()));
    assert!(stream(&out.only(), "audio").is_null());
}

#[test]
fn a_phone_video_stays_upright() {
    let v = stream(&ratecap(&["phone.mp4", "--size", "150KB", "--level", "fastest"]).only(), "video");
    assert!(v["height"].as_u64() > v["width"].as_u64());
}

#[test]
fn hdr_becomes_normal_color() {
    let v = stream(&ratecap(&["hdr.mp4", "--size", "1", "--level", "fastest"]).only(), "video");
    assert_eq!((&v["color_transfer"], &v["pix_fmt"]), (&"bt709".into(), &"yuv420p".into()));
}

#[test]
fn a_gpu_that_is_not_there_is_replaced_by_the_cpu() {
    if cfg!(target_os = "linux") {              // on a real computer there might be one
        let r = ratecap(&["big.mp4", "--size", "400KB", "--encoder", "amf", "--level", "fastest"]);
        assert!(size(&r.only()) <= 400_000 && r.text.contains("using the CPU"));
    }
}

#[test]
fn files_that_fit_are_left_alone_or_only_rewrapped() {
    let r = ratecap(&["small.mp4", "--size", "25"]);
    assert!(r.files().is_empty() && r.code == 0 && r.text.contains("1 skipped"), "{}", r.text);
    assert!(ratecap(&["small.mkv", "--size", "25"]).text.contains("already fits, not re-encoded"));
}

#[test]
fn photos_and_sound() {
    for (format, ext) in [("jpg", "jpg"), ("webp", "webp"), ("avif", "avif")] {
        let r = ratecap(&["photo.png", "--size", "200KB", "--format", format, "--level", "fastest"]);
        let out = r.only();
        assert!(size(&out) <= 200_000 && out.extension().unwrap() == ext);
    }
    for format in ["mp3", "m4a", "ogg"] {
        assert!(size(&ratecap(&["uneven.wav", "--size", "100KB", "--format", format, "--sound", "even"]).only()) <= 100_000);
    }
}

#[test]
fn trimming_and_converting() {
    let r = ratecap(&["big.mp4", "--size", "300KB", "--start", "1", "--end", "0:02.5", "--level", "fastest"]);
    let length: f64 = stream(&r.only(), "video")["duration"].as_str().unwrap().parse().unwrap();
    assert!((length - 1.5).abs() < 0.1, "{length}");
    let r = ratecap(&["big.mp4", "--convert", "mkv"]);
    assert!(r.only().ends_with("converted/big.mkv") && r.text.contains("verified identical"), "{}", r.text);
}

#[test]
fn one_broken_file_does_not_stop_the_rest() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::create_dir(folder.path().join("sub")).unwrap();
    for name in ["big.mp4", "phone.mp4", "small.mp4", "broken.mp4", "photo.png"] {
        std::fs::copy(clips().join(name), folder.path().join(name)).unwrap();
    }
    std::fs::copy(clips().join("big.mp4"), folder.path().join("sub/big.mp4")).unwrap();
    let r = ratecap(&[&folder.path().to_string_lossy(), "--size", "300KB", "--jobs", "3", "--level", "fastest"]);
    assert_eq!((r.code, r.files().len()), (1, 4), "{}", r.text);
    assert!(r.text.contains("broken.mp4") && r.text.contains("1 failed"));
    assert!(r.files().iter().all(|f| size(f) <= 300_000 && size(f) > 0));
}

#[test]
fn wrong_commands_are_refused() {
    for args in [&["--size", "25"][..], &["big.mp4", "--start", "1"], &["big.mp4", "--size", "x"], &["nothing.mp4", "--size", "5"],
                 &["photo.png", "--size", "1", "--format", "mp4"], &["photo.png", "--convert", "mp4"], &["big.mp4", "--preset", "nope"],
                 &["https://youtu.be/abc", "--size", "5"], &["big.mp4", "--size", "1", "--start", "9"]] {
        let r = ratecap(args);
        assert!(r.code == 2 && r.files().is_empty(), "{args:?}: {}\n{}", r.code, r.text);
    }
    assert_eq!(ratecap(&["big.mp4", "--size", "5KB"]).code, 1);         // too small for a video
}
