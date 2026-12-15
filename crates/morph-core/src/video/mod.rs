//! Video and audio engine (FFmpeg through `ffmpeg-next`, feature `video`).
//!
//! FFmpeg is linked dynamically and must be an LGPL build (see `docs/build-ffmpeg.md`).

#[cfg(feature = "video")]
mod engine;
/// Preview decoder for a player shown before conversion (same audio filters as the output).
#[cfg(feature = "video")]
pub mod preview;

use crate::{AudioFormat, Job, Result};
use std::sync::atomic::AtomicBool;

/// Converts a video or audio job; FFmpeg does the decoding, encoding and muxing.
#[cfg(feature = "video")]
pub fn convert(job: &Job, progress: &dyn Fn(f32), cancel: &AtomicBool) -> Result<()> {
    engine::convert(job, progress, cancel)
}

/// Converts a video or audio job; this build has no `video` feature.
#[cfg(not(feature = "video"))]
pub fn convert(_job: &Job, _progress: &dyn Fn(f32), _cancel: &AtomicBool) -> Result<()> {
    Err(crate::Error::FeatureDisabled("video"))
}

/// True when a system H.264 encoder (Media Foundation, VideoToolbox, V4L2) is usable here.
/// The UI should hide the MP4 option when it returns false.
#[cfg(feature = "video")]
pub fn h264_available() -> bool {
    engine::h264_available()
}

/// No `video` feature: no encoder at all.
#[cfg(not(feature = "video"))]
pub fn h264_available() -> bool {
    false
}

/// True when this FFmpeg build has the encoder of `f` (MP3 needs libmp3lame).
/// The UI should hide the format when it returns false.
#[cfg(feature = "video")]
pub fn audio_available(f: AudioFormat) -> bool {
    engine::audio_available(f)
}

/// No `video` feature: no encoder at all.
#[cfg(not(feature = "video"))]
pub fn audio_available(_f: AudioFormat) -> bool {
    false
}
