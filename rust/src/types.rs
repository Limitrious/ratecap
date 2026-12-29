//! The settings of a job as plain data, shared by the menus, the command line and the encoders.

use std::cmp::Ordering;
use std::fmt;
use std::path::PathBuf;

/// What went wrong. `Interrupted` is Ctrl+C and ends the program, everything else is shown to the person.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Interrupted,
    /// ffmpeg said no (the end of its error output)
    Ffmpeg(String),
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Interrupted => f.write_str("Cancelled"),
            Error::Ffmpeg(s) | Error::Other(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Other(e.to_string())
    }
}

/// Shorthand for `Err(Error::Other(...))`.
pub fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Other(message.into()))
}

/// An exact frame rate, like 30000/1001. Always in lowest terms and above zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rate {
    pub num: u64,
    pub den: u64,
}

impl Rate {
    pub const fn whole(n: u64) -> Rate {
        Rate { num: n, den: 1 }
    }

    /// None if it isn't a positive number.
    pub fn new(num: u64, den: u64) -> Option<Rate> {
        if num == 0 || den == 0 {
            return None;
        }
        let (mut a, mut b) = (num, den);
        while b > 0 {
            (a, b) = (b, a % b);
        }
        Some(Rate { num: num / a, den: den / a })
    }

    /// The closest rate with a denominator of at most 1001 for a decimal number.
    pub fn from_f64(x: f64) -> Option<Rate> {
        if !x.is_finite() || x <= 0.0 || x > 1e6 {
            return None;
        }
        let mut best = Rate::whole(1);
        let mut distance = f64::INFINITY;
        for den in 1..=1001u64 {
            let num = (x * den as f64).round() as u64;
            let d = (num as f64 / den as f64 - x).abs();
            if num > 0 && d < distance - 1e-12 {
                best = Rate::new(num, den)?;
                distance = d;
            }
        }
        Some(best)
    }

    pub fn f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }

    pub fn divided_by(self, k: u64) -> Rate {
        Rate::new(self.num, self.den * k).unwrap_or(self)
    }
}

impl PartialOrd for Rate {
    fn partial_cmp(&self, other: &Rate) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Rate {
    fn cmp(&self, other: &Rate) -> Ordering {
        (self.num as u128 * other.den as u128).cmp(&(other.num as u128 * self.den as u128))
    }
}

/// "30" or "30000/1001", the way config.json has it.
impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.den == 1 {
            write!(f, "{}", self.num)
        } else {
            write!(f, "{}/{}", self.num, self.den)
        }
    }
}

/// What a file is, or what an output format makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Video,
    Image,
    Audio,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Video, Kind::Image, Kind::Audio];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Video => "video",
            Kind::Image => "image",
            Kind::Audio => "audio",
        }
    }

    pub fn noun(self) -> &'static str {
        match self {
            Kind::Video => "videos",
            Kind::Image => "photos",
            Kind::Audio => "audio files",
        }
    }
}

/// Makes an enum whose values have a fixed name in config.json and on the command line.
macro_rules! named {
    ($(#[$doc:meta])* $name:ident { $($value:ident = $text:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($value),+ }
        #[allow(dead_code)]
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$value),+];
            pub fn name(self) -> &'static str {
                match self { $($name::$value => $text),+ }
            }
            pub fn parse(text: &str) -> Option<$name> {
                $name::ALL.iter().copied().find(|v| v.name() == text)
            }
        }
    };
}

named!(Level { Fastest = "fastest", Fast = "fast", Normal = "normal", Maximum = "maximum" });
named!(
    /// Even: quiet parts louder, loud parts softer.
    Sound { Keep = "keep", Even = "even", Mute = "mute" }
);
named!(Encoder { Cpu = "cpu", Nvenc = "nvenc", Amf = "amf", Qsv = "qsv" });

impl Level {
    /// 0 (fastest) to 3 (maximum), for tables of encoder settings.
    pub fn index(self) -> usize {
        self as usize
    }
}

impl Encoder {
    pub const GPUS: [Encoder; 3] = [Encoder::Nvenc, Encoder::Amf, Encoder::Qsv];

    pub fn label(self) -> &'static str {
        match self {
            Encoder::Cpu => "CPU",
            Encoder::Nvenc => "NVIDIA (NVENC)",
            Encoder::Amf => "AMD (AMF)",
            Encoder::Qsv => "Intel (Quick Sync)",
        }
    }
}

/// `Short` is the short side in pixels: 720 means 720p, also for upright phone videos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Auto,
    Original,
    Short(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fps {
    Original,
    Auto,
    Rate(Rate),
}

/// An output format. Compare them with ==, it goes by the name.
#[derive(Debug)]
pub struct Format {
    pub name: &'static str,
    /// with the dot
    pub ext: &'static str,
    /// what the OUTPUT is
    pub kind: Kind,
    /// the codec name GPU encoders use for it, when there are any
    pub gpu: Option<&'static str>,
    pub group: &'static str,
}

impl PartialEq for Format {
    fn eq(&self, other: &Format) -> bool {
        self.name == other.name
    }
}

/// Everything about compressing one file. `target` is in bytes, `saturation` in percent (100 = unchanged).
#[derive(Debug, Clone, PartialEq)]
pub struct Opts {
    pub target: u64,
    pub fmt: &'static Format,
    pub level: Level,
    pub encoder: Encoder,
    pub two_pass: bool,
    pub resolution: Resolution,
    pub fps: Fps,
    pub saturation: f64,
    pub sound: Sound,
}

/// The part of a file to keep, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trim {
    pub start: f64,
    pub length: f64,
}

/// What is needed to burn the recording date into a Handycam clip. `offset` is the camera's clock at the start of the file,
/// in seconds since 1970 as if the camera's time was UTC.
#[derive(Debug, Clone, PartialEq)]
pub struct Burn {
    pub offset: f64,
    pub font: PathBuf,
    pub duration: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates() {
        assert_eq!(Rate::new(60, 2), Some(Rate::whole(30)));
        assert_eq!(Rate::from_f64(12.5), Rate::new(25, 2));
        assert_eq!(Rate::from_f64(29.97002997), Rate::new(30000, 1001));
        assert!(Rate::new(30000, 1001) < Some(Rate::whole(30)));
        assert_eq!(Rate::new(30000, 1001).unwrap().to_string(), "30000/1001");
    }
}
