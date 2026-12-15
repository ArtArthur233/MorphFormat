//! Preview decoder: decoded video frames (RGBA, scaled down) and audio samples (f32, equalized)
//! of one file, for a player shown before conversion.
//!
//! Typical use, on a background thread: `Preview::open`, then `next()` in a loop, feeding
//! video chunks to the screen and audio chunks to the output device, by their `pts_secs`.
//! `seek` and `set_equalizer` may be called between two `next()`.

use super::engine::{audio_graph, init, target_dims};
use crate::{Equalizer, Error, Resize, Result};
use ffmpeg::format::stream::Disposition;
use ffmpeg::{codec, decoder, ffi, filter, format, frame, media, ChannelLayout, Rational};
use ffmpeg_next as ffmpeg;
use std::collections::VecDeque;
use std::path::Path;

/// Largest size of preview video frames; bigger sources are scaled down, aspect ratio kept.
pub const PREVIEW_MAX_W: u32 = 960;
pub const PREVIEW_MAX_H: u32 = 540;

/// What a file holds, known as soon as it is open.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewInfo {
    /// Duration in seconds, 0.0 when the container does not tell.
    pub duration_secs: f64,
    pub has_video: bool,
    /// Size of the video chunks (`0` without video): the source's display size fitted in
    /// `PREVIEW_MAX_W` x `PREVIEW_MAX_H`, never upscaled.
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
}

/// One piece of decoded media, in file order.
#[derive(Debug, Clone, PartialEq)]
pub enum Chunk {
    /// One video frame: `width * height * 4` bytes of RGBA, rows packed (no padding).
    Video {
        pts_secs: f64,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// Audio samples, interleaved f32 at the rate and channel count given to `Preview::open`,
    /// with the equalizer applied.
    Audio { pts_secs: f64, samples: Vec<f32> },
}

struct VideoPart {
    idx: usize,
    tb: Rational,
    dec: decoder::Video,
    graph: filter::Graph,
    sink_tb: Rational,
}

struct AudioPart {
    idx: usize,
    tb: Rational,
    dec: decoder::Audio,
    graph: filter::Graph,
    sink_tb: Rational,
    /// `aformat` tail of the graph (requested rate and layout).
    tail: String,
    /// Where the next chunk starts when a frame has no timestamp.
    clock: f64,
}

/// Decodes one file on demand: one demuxer, the best video and audio streams.
/// `Send`: open it on the thread that reads it, or move it there.
pub struct Preview {
    ictx: format::context::Input,
    info: PreviewInfo,
    video: Option<VideoPart>,
    audio: Option<AudioPart>,
    eq: Equalizer,
    rate: u32,
    channels: u16,
    pending: VecDeque<Chunk>,
    /// Container start time (s), subtracted so chunks run from 0 to the duration.
    start: f64,
    /// After a seek: chunks before this time are decoded but dropped.
    skip_until: f64,
    eof: bool,
}

fn ff(e: ffmpeg::Error) -> Error {
    Error::Unsupported(format!("ffmpeg: {e}"))
}

fn secs(ts: i64, tb: Rational) -> f64 {
    ts as f64 * f64::from(tb.numerator()) / f64::from(tb.denominator().max(1))
}

impl Preview {
    /// Opens `path` for preview; audio chunks will hold `audio_channels` interleaved channels
    /// at `audio_rate` Hz (e.g. the output device's 48000, 2). The equalizer starts flat.
    pub fn open(path: &Path, audio_rate: u32, audio_channels: u16) -> Result<Preview> {
        if audio_rate == 0 || audio_channels == 0 {
            return Err(Error::Unsupported(
                "preview needs an audio rate and at least one channel".into(),
            ));
        }
        init();
        let ictx = format::input(path).map_err(ff)?;
        // Cover art (an attached picture) is not a video: the file previews as audio only.
        let vidx = ictx
            .streams()
            .best(media::Type::Video)
            .filter(|s| !s.disposition().contains(Disposition::ATTACHED_PIC))
            .map(|s| s.index());
        let aidx = ictx.streams().best(media::Type::Audio).map(|s| s.index());
        let video = vidx.map(|i| video_part(&ictx, i)).transpose()?;
        let duration = ictx.duration();
        // SAFETY: reads a plain field of the open input context.
        let start = unsafe { (*ictx.as_ptr()).start_time };
        let mut p = Preview {
            info: PreviewInfo {
                duration_secs: if duration > 0 {
                    duration as f64 / f64::from(ffi::AV_TIME_BASE)
                } else {
                    0.0
                },
                has_video: video.is_some(),
                width: video.as_ref().map_or(0, |v| v.size().0),
                height: video.as_ref().map_or(0, |v| v.size().1),
                has_audio: aidx.is_some(),
            },
            video,
            audio: None,
            eq: Equalizer::default(),
            rate: audio_rate,
            channels: audio_channels,
            pending: VecDeque::new(),
            start: if start == ffi::AV_NOPTS_VALUE {
                0.0
            } else {
                start as f64 / f64::from(ffi::AV_TIME_BASE)
            },
            skip_until: f64::NEG_INFINITY,
            eof: false,
            ictx,
        };
        if let Some(i) = aidx {
            let st = p
                .ictx
                .stream(i)
                .ok_or_else(|| ff(ffmpeg::Error::StreamNotFound))?;
            let tb = st.time_base();
            let dec = codec::context::Context::from_parameters(st.parameters())
                .and_then(|c| c.decoder().audio())
                .map_err(ff)?;
            let layout = ChannelLayout::default(i32::from(audio_channels));
            let tail = format!(
                "aformat=sample_fmts=flt:sample_rates={audio_rate}:channel_layouts=0x{:x}",
                layout.bits()
            );
            let mut graph = audio_graph(&dec, tb, &p.eq, &tail).map_err(ff)?;
            p.audio = Some(AudioPart {
                idx: i,
                tb,
                sink_tb: sink_tb(&mut graph)?,
                dec,
                graph,
                tail,
                clock: 0.0,
            });
        }
        Ok(p)
    }

    /// What the file holds.
    pub fn info(&self) -> PreviewInfo {
        self.info
    }

    /// The equalizer in use (flat after `open`).
    pub fn equalizer(&self) -> Equalizer {
        self.eq
    }

    /// Applies `eq` to the audio from now on, with the same filters as the conversion.
    /// Audio chunks already decoded (at most one packet's worth) keep the previous one.
    pub fn set_equalizer(&mut self, eq: Equalizer) -> Result<()> {
        if eq == self.eq {
            return Ok(());
        }
        self.eq = eq;
        if let Some(a) = self.audio.as_mut() {
            a.graph = audio_graph(&a.dec, a.tb, &eq, &a.tail).map_err(ff)?;
            a.sink_tb = sink_tb(&mut a.graph)?;
        }
        Ok(())
    }

    /// Jumps to `secs` (clamped to 0 and up): the next chunks start at or right after it
    /// (decoding resumes at the previous keyframe; earlier frames are dropped).
    pub fn seek(&mut self, secs: f64) -> Result<()> {
        let secs = secs.max(0.0);
        let ts = ((secs + self.start) * f64::from(ffi::AV_TIME_BASE)) as i64;
        // max_ts is inclusive: lands on the keyframe at or before `ts`.
        self.ictx.seek(ts, ..ts).map_err(ff)?;
        self.pending.clear();
        self.skip_until = secs;
        self.eof = false;
        if let Some(v) = self.video.as_mut() {
            v.dec.flush();
        }
        if let Some(a) = self.audio.as_mut() {
            a.dec.flush();
            // A fresh graph: no filter state nor buffered samples from before the seek.
            a.graph = audio_graph(&a.dec, a.tb, &self.eq, &a.tail).map_err(ff)?;
            a.sink_tb = sink_tb(&mut a.graph)?;
            a.clock = secs;
        }
        Ok(())
    }

    /// The next chunk in file order, `None` at the end of the file.
    #[allow(clippy::should_implement_trait)] // fallible: not an `Iterator`
    pub fn next(&mut self) -> Result<Option<Chunk>> {
        loop {
            if let Some(c) = self.pending.pop_front() {
                return Ok(Some(c));
            }
            if self.eof {
                return Ok(None);
            }
            self.decode_more().map_err(ff)?;
        }
    }

    /// Reads one packet and queues what it decodes to; at the end, flushes everything.
    fn decode_more(&mut self) -> std::result::Result<(), ffmpeg::Error> {
        let packet = self.ictx.packets().next().map(|(s, p)| (s.index(), p));
        let Some((i, packet)) = packet else {
            self.eof = true;
            if let Some(v) = self.video.as_mut() {
                v.dec.send_eof()?;
            }
            if let Some(a) = self.audio.as_mut() {
                a.dec.send_eof()?;
            }
            self.pull_video()?;
            self.pull_audio(true)?;
            return Ok(());
        };
        if self.video.as_ref().is_some_and(|v| v.idx == i) {
            if let Some(v) = self.video.as_mut() {
                v.dec.send_packet(&packet)?;
            }
            self.pull_video()?;
        } else if self.audio.as_ref().is_some_and(|a| a.idx == i) {
            if let Some(a) = self.audio.as_mut() {
                a.dec.send_packet(&packet)?;
            }
            self.pull_audio(false)?;
        }
        Ok(())
    }

    fn pull_video(&mut self) -> std::result::Result<(), ffmpeg::Error> {
        let Some(v) = self.video.as_mut() else {
            return Ok(());
        };
        let mut f = frame::Video::empty();
        let mut out = frame::Video::empty();
        while v.dec.receive_frame(&mut f).is_ok() {
            let ts = f.timestamp();
            if ts.is_some_and(|t| secs(t, v.tb) - self.start < self.skip_until) {
                continue; // before the seek target: not worth scaling
            }
            f.set_pts(ts);
            v.graph
                .get("in")
                .ok_or(ffmpeg::Error::FilterNotFound)?
                .source()
                .add(&f)?;
            let mut sink = v.graph.get("out").ok_or(ffmpeg::Error::FilterNotFound)?;
            while sink.sink().frame(&mut out).is_ok() {
                let (w, h) = (out.width(), out.height());
                let stride = out.stride(0);
                let row = w as usize * 4;
                let mut rgba = Vec::with_capacity(row * h as usize);
                for y in 0..h as usize {
                    rgba.extend_from_slice(&out.data(0)[y * stride..y * stride + row]);
                }
                self.pending.push_back(Chunk::Video {
                    pts_secs: out.pts().map_or(0.0, |p| secs(p, v.sink_tb) - self.start),
                    width: w,
                    height: h,
                    rgba,
                });
            }
        }
        Ok(())
    }

    fn pull_audio(&mut self, flush: bool) -> std::result::Result<(), ffmpeg::Error> {
        let Some(a) = self.audio.as_mut() else {
            return Ok(());
        };
        let mut f = frame::Audio::empty();
        while a.dec.receive_frame(&mut f).is_ok() {
            let ts = f.timestamp();
            f.set_pts(ts);
            a.graph
                .get("in")
                .ok_or(ffmpeg::Error::FilterNotFound)?
                .source()
                .add(&f)?;
        }
        if flush {
            a.graph
                .get("in")
                .ok_or(ffmpeg::Error::FilterNotFound)?
                .source()
                .flush()?;
        }
        let ch = usize::from(self.channels);
        let mut out = frame::Audio::empty();
        let mut sink = a.graph.get("out").ok_or(ffmpeg::Error::FilterNotFound)?;
        while sink.sink().frame(&mut out).is_ok() {
            let n = out.samples() * ch;
            let pts = out
                .pts()
                .map_or(a.clock, |p| secs(p, a.sink_tb) - self.start);
            a.clock = pts + out.samples() as f64 / f64::from(self.rate);
            if a.clock <= self.skip_until {
                continue;
            }
            // Packed flt: plane 0 holds `samples * channels` native-endian f32.
            let (raw, _) = out.data(0)[..n * 4].as_chunks::<4>();
            let samples = raw.iter().map(|b| f32::from_ne_bytes(*b)).collect();
            self.pending.push_back(Chunk::Audio {
                pts_secs: pts,
                samples,
            });
        }
        Ok(())
    }
}

impl VideoPart {
    fn size(&self) -> (u32, u32) {
        preview_dims(&self.dec)
    }
}

/// Display size (sample aspect ratio applied) fitted in the preview box, never upscaled.
fn preview_dims(dec: &decoder::Video) -> (u32, u32) {
    let sar = dec.aspect_ratio();
    let w = if sar.numerator() > 0 && sar.denominator() > 0 {
        (f64::from(dec.width()) * f64::from(sar.numerator()) / f64::from(sar.denominator())).round()
            as u32
    } else {
        dec.width()
    };
    let fit = Resize::Fit {
        max_w: PREVIEW_MAX_W,
        max_h: PREVIEW_MAX_H,
    };
    target_dims(w.max(1), dec.height().max(1), Some(fit))
}

fn sink_tb(graph: &mut filter::Graph) -> Result<Rational> {
    let mut sink = graph
        .get("out")
        .ok_or_else(|| ff(ffmpeg::Error::FilterNotFound))?;
    Ok(sink.sink().time_base())
}

fn video_part(ictx: &format::context::Input, idx: usize) -> Result<VideoPart> {
    let st = ictx
        .stream(idx)
        .ok_or_else(|| ff(ffmpeg::Error::StreamNotFound))?;
    let tb = st.time_base();
    let dec = codec::context::Context::from_parameters(st.parameters())
        .and_then(|c| c.decoder().video())
        .map_err(ff)?;
    let (w, h) = preview_dims(&dec);
    let mut graph = filter::Graph::new();
    let args = format!(
        "video_size={}x{}:pix_fmt={}:time_base={}/{}:pixel_aspect=1/1",
        dec.width(),
        dec.height(),
        ffi::AVPixelFormat::from(dec.format()) as i32,
        tb.numerator(),
        tb.denominator(),
    );
    let build = |g: &mut filter::Graph| -> std::result::Result<(), ffmpeg::Error> {
        g.add(
            &filter::find("buffer").ok_or(ffmpeg::Error::FilterNotFound)?,
            "in",
            &args,
        )?;
        g.add(
            &filter::find("buffersink").ok_or(ffmpeg::Error::FilterNotFound)?,
            "out",
            "",
        )?;
        g.output("in", 0)?
            .input("out", 0)?
            .parse(&format!("scale={w}:{h}:flags=bilinear,format=rgba"))?;
        g.validate()
    };
    build(&mut graph).map_err(ff)?;
    Ok(VideoPart {
        idx,
        tb,
        sink_tb: sink_tb(&mut graph)?,
        dec,
        graph,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_is_send() {
        fn send<T: Send>() {}
        send::<Preview>();
    }
}
