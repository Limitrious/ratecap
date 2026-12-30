//! Running ffmpeg: live progress, real error messages, cancelling, and which GPU encoders work.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::common::which;
use crate::progress::Lane;
use crate::types::{Encoder, Error, Result};

pub const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
/// Ffmpeg can freeze after an encoder error instead of exiting.
const STALL: Duration = Duration::from_secs(90);

/// Builds a list of arguments from strings, paths and numbers: `args!["-i", path, "-crf", 18]`.
#[macro_export]
macro_rules! args {
    ($($x:expr),* $(,)?) => { vec![$($crate::ffmpeg::Arg::from($x).0),*] };
}

/// One command line argument.
pub struct Arg(pub OsString);
macro_rules! arg_from {
    ($($t:ty => |$x:ident| $e:expr),* $(,)?) => { $(impl From<$t> for Arg { fn from($x: $t) -> Arg { Arg($e) } })* };
}
arg_from! {
    &str => |x| x.into(), String => |x| x.into(), &String => |x| x.into(), &Path => |x| x.into(),
    std::path::PathBuf => |x| x.into(), &std::path::PathBuf => |x| x.into(), i32 => |x| x.to_string().into(),
    u32 => |x| x.to_string().into(), u64 => |x| x.to_string().into(), usize => |x| x.to_string().into(),
}
pub type Args = Vec<OsString>;

pub fn ffmpeg_is_here() -> bool {
    which("ffmpeg").is_some() && which("ffprobe").is_some()
}

// ── programs that can be stopped ──

/// A started program. Chocolatey puts a small launcher in PATH that starts the real ffmpeg. Killing only the launcher would
/// leave the real one running, so on Windows both go into a job, and the whole job is stopped.
pub struct Program {
    child: Child,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl Program {
    pub fn start(cmd: &mut Command) -> std::io::Result<Program> {
        let child = cmd.spawn()?;
        Ok(Program {
            #[cfg(windows)]
            job: job_with(&child),
            child,
        })
    }

    pub fn kill(&mut self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            use std::os::windows::io::AsRawHandle;
            if unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(job.as_raw_handle(), 1) } != 0 {
                return;
            }
        }
        let _ = self.child.kill();
    }
}

impl std::ops::Deref for Program {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.child
    }
}

impl std::ops::DerefMut for Program {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

/// A job with the program in it. Everything the program starts from now on belongs to it too.
#[cfg(windows)]
fn job_with(child: &Child) -> Option<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let job = OwnedHandle::from_raw_handle(job);
        (AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) != 0).then_some(job)
    }
}

// ── every running program, so that Ctrl+C can stop them all ──

static CANCELLED: AtomicBool = AtomicBool::new(false);

fn active() -> &'static Mutex<HashMap<u64, Arc<Mutex<Program>>>> {
    static ACTIVE: OnceLock<Mutex<HashMap<u64, Arc<Mutex<Program>>>>> = OnceLock::new();
    ACTIVE.get_or_init(Default::default)
}

pub fn cancelled() -> bool {
    CANCELLED.load(Ordering::SeqCst)
}

/// Ctrl+C: stop every running program, and let no new one start.
pub fn kill_active() {
    CANCELLED.store(true, Ordering::SeqCst);
    for child in active().lock().unwrap().values() {
        child.lock().unwrap().kill();
    }
}

/// A started program that is stopped when this is dropped.
struct Running {
    id: u64,
    child: Arc<Mutex<Program>>,
}

impl Running {
    fn start(cmd: &mut Command) -> Result<Running> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if cancelled() {
            return Err(Error::Interrupted);
        }
        let child = Arc::new(Mutex::new(Program::start(cmd)?));
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        active().lock().unwrap().insert(id, child.clone());
        if cancelled() {
            child.lock().unwrap().kill();       // cancelled while this one was starting
        }
        Ok(Running { id, child })
    }

    fn kill(&self) {
        self.child.lock().unwrap().kill();
    }

    /// Wait for the end, true if it went well. Doesn't hold the lock, so it can still be killed.
    fn wait(&self) -> bool {
        loop {
            match self.child.lock().unwrap().try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {}
                Err(_) => return false,
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill();
        let _ = self.child.lock().unwrap().wait();
        active().lock().unwrap().remove(&self.id);
    }
}

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

fn read_all(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut data = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut data);
        }
        data
    })
}

/// Run a program and collect what it prints. It is stopped after `timeout`.
pub fn capture(program: &str, args: &[OsString], timeout: Duration) -> Result<Output> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let run = Running::start(&mut cmd)?;
    let (out, err) = {
        let mut child = run.child.lock().unwrap();
        (read_all(child.stdout.take()), read_all(child.stderr.take()))
    };
    let (finished, waiting) = mpsc::channel::<()>();
    let child = run.child.clone();
    std::thread::spawn(move || {
        if waiting.recv_timeout(timeout) == Err(mpsc::RecvTimeoutError::Timeout) {
            child.lock().unwrap().kill();
        }
    });
    let ok = run.wait();
    drop(finished);
    let text = |t: std::thread::JoinHandle<Vec<u8>>| String::from_utf8_lossy(&t.join().unwrap_or_default()).into_owned();
    let output = Output { ok, stdout: text(out), stderr: text(err) };
    if cancelled() { Err(Error::Interrupted) } else { Ok(output) }
}

/// Run a program and give every line it prints to `on_line` right away. The lines are not kept in the output.
pub fn run_lines(program: &Path, args: &[OsString], mut on_line: impl FnMut(&str)) -> Result<Output> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let run = Running::start(&mut cmd)?;
    let (stdout, err) = {
        let mut child = run.child.lock().unwrap();
        (child.stdout.take(), read_all(child.stderr.take()))
    };
    if let Some(stdout) = stdout {
        let (mut lines, mut line) = (BufReader::new(stdout), Vec::new());
        while lines.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
            on_line(String::from_utf8_lossy(&line).trim_end());
            line.clear();
        }
    }
    let ok = run.wait();
    let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    if cancelled() { Err(Error::Interrupted) } else { Ok(Output { ok, stdout: String::new(), stderr }) }
}

/// Run ffmpeg with `args` (inputs, options, output). With a lane and the length of the output in seconds the bar moves.
/// `cwd` is the folder it runs in.
pub fn run_ffmpeg(args: &[OsString], lane: Option<&Lane>, duration: Option<f64>, cwd: Option<&Path>) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats", "-progress", "pipe:1"])
        .args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let run = Running::start(&mut cmd)?;
    let (stdout, stderr) = {
        let mut child = run.child.lock().unwrap();
        (child.stdout.take(), child.stderr.take())
    };
    let complained = Arc::new(Mutex::new(Vec::<u8>::new()));
    let log = complained.clone();
    let err_reader = std::thread::spawn(move || {
        let (Some(mut pipe), mut buf) = (stderr, [0u8; 4096]) else { return };
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            let mut log = log.lock().unwrap();
            log.extend_from_slice(&buf[..n]);
            if log.len() > 65536 {
                log.drain(..32768);
            }
        }
    });
    let (line_tx, lines) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in stdout.into_iter().flat_map(|p| BufReader::new(p).lines()).map_while(|l| l.ok()) {
            if line_tx.send(line).is_err() {
                return;
            }
        }
    });
    let mut last = Instant::now();
    loop {
        match lines.recv_timeout(Duration::from_secs(5)) {
            Ok(line) => {
                last = Instant::now();
                let us = line.strip_prefix("out_time_us=").and_then(|x| x.trim().parse::<f64>().ok());
                if let (Some(lane), Some(duration), Some(us)) = (lane, duration, us) {
                    lane.tick(us / 1e6 / duration);
                }
            }
            // it reported an error and then showed no sign of life for a while: don't let one file hang a whole batch
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last.elapsed() > STALL && !complained.lock().unwrap().is_empty() {
                    run.kill();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let ok = run.wait();
    let _ = err_reader.join();
    if cancelled() {
        return Err(Error::Interrupted);
    }
    if ok {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&complained.lock().unwrap()).trim().to_string();
    let start = text.char_indices().rev().nth(799).map_or(0, |(i, _)| i);
    Err(Error::Ffmpeg(if text.is_empty() { "ffmpeg failed without saying why".into() } else { text[start..].to_string() }))
}

// ── what this ffmpeg can do ──

/// `ffmpeg -encoders` lists GPU encoders even on computers without that GPU, so actually try it.
fn encoder_works(name: &str) -> bool {
    let fmt = if name.ends_with("nvenc") { "yuv420p" } else { "nv12" };
    let args = args!["-hide_banner", "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "color=black:s=640x480:d=0.2",
                     "-c:v", name, "-pix_fmt", fmt, "-f", "null", "-"];
    capture("ffmpeg", &args, Duration::from_secs(30)).is_ok_and(|r| r.ok)
}

/// The GPUs that can really encode `codec` (h264 / hevc / av1) on this computer.
pub fn gpu_encoders(codec: Option<&'static str>) -> Vec<Encoder> {
    static KNOWN: OnceLock<Mutex<HashMap<&'static str, Vec<Encoder>>>> = OnceLock::new();
    let Some(codec) = codec else { return Vec::new() };
    let mut known = KNOWN.get_or_init(Default::default).lock().unwrap();
    known.entry(codec).or_insert_with(|| {
        let tries = Encoder::GPUS.map(|g| (g, std::thread::spawn(move || encoder_works(&format!("{codec}_{}", g.name())))));
        tries.into_iter().filter_map(|(g, t)| t.join().unwrap_or(false).then_some(g)).collect()
    }).clone()
}

/// Whether this ffmpeg build includes a filter (zscale is missing from some).
pub fn has_filter(name: &str) -> bool {
    static FILTERS: OnceLock<Vec<String>> = OnceLock::new();
    FILTERS.get_or_init(|| {
        let out = capture("ffmpeg", &args!["-hide_banner", "-filters"], Duration::from_secs(30));
        let text = out.map(|o| o.stdout).unwrap_or_default();
        text.lines().filter_map(|l| l.split_whitespace().nth(1).map(str::to_string)).collect()
    }).iter().any(|f| f == name)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// The ffplay that Chocolatey puts in PATH is a launcher like this one.
    #[test]
    fn stopping_also_stops_what_a_launcher_started() {
        let endless = ["/c", "ffmpeg", "-v", "error", "-progress", "pipe:1", "-re", "-f", "lavfi", "-i", "testsrc", "-f", "null", "-"];
        let mut program = Program::start(Command::new("cmd").args(endless).stdin(Stdio::null()).stdout(Stdio::piped())).unwrap();
        let mut out = BufReader::new(program.stdout.take().unwrap());
        let mut text = String::new();
        while text.trim().is_empty() {
            assert!(out.read_line(&mut text).unwrap() > 0);         // ffmpeg itself is running
        }
        let began = Instant::now();
        program.kill();
        out.read_to_string(&mut text).unwrap();                     // ends only when nobody holds the other end any more
        program.wait().unwrap();
        assert!(began.elapsed() < Duration::from_secs(10));
    }
}
