//! Public data types of the conversion API.

use std::path::PathBuf;

/// Raster image format (`Heic` is input only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Jpeg,
    Png,
    WebP,
    Gif,
    Bmp,
    Heic,
}

impl ImageFormat {
    /// File extension used for outputs, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::WebP => "webp",
            Self::Gif => "gif",
            Self::Bmp => "bmp",
            Self::Heic => "heic",
        }
    }
}

/// Video output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoFormat {
    Mp4H264,
    WebmVp9,
    WebmAv1,
    MkvRemux,
    Gif,
}

impl VideoFormat {
    /// File extension used for outputs, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4H264 => "mp4",
            Self::WebmVp9 | Self::WebmAv1 => "webm",
            Self::MkvRemux => "mkv",
            Self::Gif => "gif",
        }
    }
}

/// Audio-only output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioFormat {
    M4aAac,
    Opus,
    Mp3,
    Wav,
    Flac,
}

impl AudioFormat {
    /// File extension used for outputs, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::M4aAac => "m4a",
            Self::Opus => "opus",
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
            Self::Flac => "flac",
        }
    }
}

/// A target format: image, video or audio only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputFormat {
    Image(ImageFormat),
    Video(VideoFormat),
    Audio(AudioFormat),
}

impl OutputFormat {
    /// File extension used for outputs, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Image(f) => f.extension(),
            Self::Video(f) => f.extension(),
            Self::Audio(f) => f.extension(),
        }
    }
}

/// What kind of file an input is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputKind {
    Image(ImageFormat),
    Video,
    Audio,
}

/// How to resize the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resize {
    /// Scale to this percentage of the original size.
    Percent(u8),
    /// Fit within the box, keeping the aspect ratio.
    Fit { max_w: u32, max_h: u32 },
    /// Shorter side at most this many pixels (720 = 720p, also for portrait), never upscaled.
    ShortSide(u32),
}

/// Whether to keep or drop metadata (EXIF, location...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metadata {
    Keep,
    Strip,
}

/// Tunable conversion settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ConvertOptions {
    /// Quality from 1 to 100.
    pub quality: u8,
    /// Optional resize.
    pub resize: Option<Resize>,
    /// Metadata policy.
    pub metadata: Metadata,
    /// Video bitrate in kbit/s, overriding `quality` when set.
    pub video_bitrate_kbps: Option<u32>,
    /// Equalizer applied to the audio of video and audio outputs (flat = untouched audio).
    /// A non-flat equalizer makes `MkvRemux` re-encode its audio to Opus (the video is still copied).
    pub equalizer: Equalizer,
}

impl Default for ConvertOptions {
    /// Quality 90, no resize, metadata stripped (privacy first), flat equalizer.
    fn default() -> Self {
        Self {
            quality: 90,
            resize: None,
            metadata: Metadata::Strip,
            video_bitrate_kbps: None,
            equalizer: Equalizer::default(),
        }
    }
}

/// Centre frequencies (Hz) of the 10 equalizer bands, one octave apart.
pub const EQ_BANDS_HZ: [u32; 10] = [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];

/// Largest boost or cut (dB) of a band and of the volume; values beyond are clamped.
pub const EQ_MAX_DB: f32 = 12.0;

/// A 10-band graphic equalizer, an output volume and a reverb, applied per file.
///
/// `gains_db[i]` is the gain of the band centred on `EQ_BANDS_HZ[i]`, in -12..=12 dB;
/// `volume_db` is a global gain in -12..=12 dB. Out-of-range values are clamped and
/// everything is rounded to 0.1 dB when the filters are built.
/// `reverb_mix` (0 = off) and `reverb_room` (small to large room) are percentages, 0..=100.
/// `Default` is flat, reverb off, room 50 %.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Equalizer {
    pub gains_db: [f32; 10],
    pub volume_db: f32,
    pub reverb_mix: f32,
    pub reverb_room: f32,
}

impl Default for Equalizer {
    fn default() -> Self {
        preset([0.0; 10])
    }
}

/// Clamps a percentage to 0..=100 and rounds it to 1 % (NaN counts as 0).
fn pct(v: f32) -> f32 {
    if v.is_nan() {
        return 0.0;
    }
    v.clamp(0.0, 100.0).round()
}

/// Reverb as two cascaded multi-tap `aecho` filters (early reflections, then a sparser
/// tail), or `None` when off. FFmpeg has no reverb filter; enough taps sound diffuse.
fn reverb_spec(mix: f32, room: f32) -> Option<String> {
    let (mix, room) = (pct(mix) / 100.0, pct(room) / 100.0);
    if mix == 0.0 {
        return None;
    }
    let scale = 0.5 + 1.5 * room; // delay multiplier: small room 0.5x, large 2x
    let tail = 0.45 + 0.4 * room; // how slowly the echoes fade
    let stage = |delays: &[f32]| {
        let mut ds = Vec::new();
        let mut gs = Vec::new();
        let mut sum = 0.0;
        for (k, d) in delays.iter().enumerate() {
            let g = (mix * 0.8 * tail.powi(k as i32 + 1)).max(0.001);
            sum += g;
            ds.push(format!("{:.0}", d * scale));
            gs.push(format!("{g:.3}"));
        }
        // Keeps the level close to the dry sound; the limiter catches the rest.
        let out = 1.0 / (1.0 + 0.5 * sum);
        format!("aecho=1:{out:.3}:{}:{}", ds.join("|"), gs.join("|"))
    };
    Some(format!(
        "{},{}",
        stage(&[11.0, 17.0, 23.0, 31.0, 41.0, 47.0]),
        stage(&[67.0, 89.0, 113.0, 149.0])
    ))
}

/// Clamps to ±`EQ_MAX_DB` and rounds to 0.1 dB (NaN counts as 0).
fn eq_db(v: f32) -> f32 {
    if v.is_nan() {
        return 0.0;
    }
    (v.clamp(-EQ_MAX_DB, EQ_MAX_DB) * 10.0).round() / 10.0
}

const fn preset(gains_db: [f32; 10]) -> Equalizer {
    Equalizer {
        gains_db,
        volume_db: 0.0,
        reverb_mix: 0.0,
        reverb_room: 50.0,
    }
}

static PRESETS: [(&str, Equalizer); 6] = [
    ("Flat", preset([0.0; 10])),
    (
        "Bass boost",
        preset([6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ),
    (
        "Treble boost",
        preset([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 4.0, 5.0, 6.0]),
    ),
    (
        "Voice / Podcast",
        preset([-8.0, -6.0, -3.0, 0.0, 1.0, 2.0, 3.0, 3.0, 1.0, -2.0]),
    ),
    (
        "Loudness",
        preset([5.0, 4.0, 2.0, 0.0, -1.0, -1.0, 0.0, 2.0, 3.0, 4.0]),
    ),
    (
        "Bass cut",
        preset([-10.0, -8.0, -5.0, -2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ),
];

impl Equalizer {
    /// True when the audio is left untouched (every band and the volume at 0 dB, no reverb).
    pub fn is_flat(&self) -> bool {
        self.gains_db.iter().all(|&g| eq_db(g) == 0.0)
            && eq_db(self.volume_db) == 0.0
            && pct(self.reverb_mix) == 0.0
    }

    /// Named presets, "Flat" first, in display order.
    pub fn presets() -> &'static [(&'static str, Equalizer)] {
        &PRESETS
    }

    /// FFmpeg audio filter chain applying this equalizer to audio at `sample_rate` Hz,
    /// or `None` when flat. Converts to float first; one peaking `equalizer` per non-zero
    /// band (bands at or above the Nyquist frequency are skipped), then the reverb, then
    /// `volume`, then an `alimiter` (no latency, no auto-level) when anything boosts or the
    /// reverb is on, so the result does not clip.
    pub fn filter_spec(&self, sample_rate: u32) -> Option<String> {
        if self.is_flat() {
            return None;
        }
        let mut f = vec!["aformat=sample_fmts=flt|fltp".to_string()];
        let mut max_band = 0.0f32;
        for (&hz, &g) in EQ_BANDS_HZ.iter().zip(&self.gains_db) {
            let g = eq_db(g);
            if g != 0.0 && hz * 2 < sample_rate {
                f.push(format!("equalizer=f={hz}:t=o:w=1:g={g:.1}"));
                max_band = max_band.max(g);
            }
        }
        let reverb = reverb_spec(self.reverb_mix, self.reverb_room);
        let has_reverb = reverb.is_some();
        f.extend(reverb);
        let volume = eq_db(self.volume_db);
        if volume != 0.0 {
            f.push(format!("volume={volume:.1}dB"));
        }
        // Adjacent one-octave bands overlap: any boost may add up past 0 dB.
        if volume > 0.0 || max_band > 0.0 || has_reverb {
            f.push("alimiter=level=0:latency=1".into());
        }
        Some(f.join(","))
    }
}

/// One conversion to run.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    /// Source file.
    pub input: PathBuf,
    /// Destination file (must not exist; see `output_path`).
    pub output: PathBuf,
    /// Target format.
    pub format: OutputFormat,
    /// Settings.
    pub options: ConvertOptions,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_and_clamping() {
        assert!(Equalizer::default().is_flat());
        assert_eq!(Equalizer::default().filter_spec(48_000), None);
        let mut e = Equalizer::default();
        e.gains_db[0] = 0.01; // rounds to 0
        e.volume_db = f32::NAN;
        assert!(e.is_flat());
        e.gains_db[9] = 0.5;
        assert!(!e.is_flat());
        assert!(ConvertOptions::default().equalizer.is_flat());
    }

    #[test]
    fn filter_spec_chains_bands_volume_and_limiter() {
        let mut e = Equalizer::default();
        e.gains_db[0] = 40.0; // clamped to +12
        e.gains_db[5] = -3.04;
        e.gains_db[9] = 6.0;
        e.volume_db = -2.0;
        assert_eq!(
            e.filter_spec(48_000).unwrap(),
            "aformat=sample_fmts=flt|fltp,equalizer=f=31:t=o:w=1:g=12.0,\
             equalizer=f=1000:t=o:w=1:g=-3.0,equalizer=f=16000:t=o:w=1:g=6.0,\
             volume=-2.0dB,alimiter=level=0:latency=1"
        );
        // 16 kHz is above Nyquist at 22.05 kHz: skipped.
        assert!(!e.filter_spec(22_050).unwrap().contains("f=16000"));
        // Cuts only: no limiter.
        let cut = Equalizer {
            gains_db: [-6.0; 10],
            ..Equalizer::default()
        };
        let s = cut.filter_spec(48_000).unwrap();
        assert!(!s.contains("alimiter") && !s.contains("volume"), "{s}");
        assert_eq!(s.matches("equalizer=").count(), 10);
        // Overlapping boosts can clip even with the volume down: limiter kept.
        let wide = Equalizer {
            gains_db: [6.0; 10],
            volume_db: -6.0,
            ..Equalizer::default()
        };
        assert!(wide
            .filter_spec(48_000)
            .unwrap()
            .ends_with("alimiter=level=0:latency=1"));
    }

    #[test]
    fn reverb_is_off_at_zero_and_grows_with_the_room() {
        let mut e = Equalizer {
            reverb_room: 100.0,
            ..Equalizer::default()
        };
        assert!(e.is_flat(), "room alone does nothing");
        e.reverb_mix = 40.0;
        assert!(!e.is_flat());
        let large = e.filter_spec(48_000).unwrap();
        assert_eq!(large.matches("aecho=").count(), 2, "{large}");
        assert!(large.ends_with("alimiter=level=0:latency=1"), "{large}");
        // 149 ms tap: 2x in a large room, 0.5x in a small one.
        assert!(large.contains("|298:"), "{large}");
        e.reverb_room = 0.0;
        assert!(e.filter_spec(48_000).unwrap().contains("|74:"));
        e.reverb_mix = f32::NAN;
        assert!(e.is_flat());
    }

    #[test]
    fn presets_start_flat_and_differ() {
        let p = Equalizer::presets();
        assert_eq!(p.len(), 6);
        assert_eq!(p[0], ("Flat", Equalizer::default()));
        assert!(p[1..].iter().all(|(_, e)| !e.is_flat()));
    }
}
