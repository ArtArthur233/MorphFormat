//! End-to-end video conversions on clips generated with FFmpeg's own encoders at runtime.
#![cfg(feature = "video")]

use ffmpeg::{codec, encoder, filter, format, frame, media, Dictionary, Packet, Rational};
use ffmpeg_next as ffmpeg;
use morph_core::video::preview::{Chunk, Preview};
use morph_core::{
    convert, detect_input, AudioFormat, ConvertOptions, Equalizer, Error, InputKind, Job, Metadata,
    OutputFormat, Resize, VideoFormat,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

const LOCATION: &str = "+48.8584+002.2945/";

fn graph(sink: &str, spec: &str) -> filter::Graph {
    let mut g = filter::Graph::new();
    g.add(&filter::find(sink).unwrap(), "out", "").unwrap();
    g.input("out", 0).unwrap().parse(spec).unwrap();
    g.validate().unwrap();
    g
}

fn flush(
    enc: &mut encoder::encoder::Encoder,
    octx: &mut format::context::Output,
    idx: usize,
    from: Rational,
) {
    let to = octx.stream(idx).unwrap().time_base();
    let mut p = Packet::empty();
    while enc.receive_packet(&mut p).is_ok() {
        p.set_stream(idx);
        p.rescale_ts(from, to);
        p.write_interleaved(octx).unwrap();
    }
}

/// Writes a 1 s 320x240 15 fps clip with a stereo sine track, in the container deduced from `path`.
fn make_clip(path: &Path, vcodec: &str, acodec: &str, tags: bool) {
    make_media(path, Some(vcodec), Some((acodec, 48_000)), tags);
}

/// Like [`make_clip`], with the video or the audio track (codec, sample rate) left out when `None`.
fn make_media(path: &Path, vcodec: Option<&str>, audio: Option<(&str, i32)>, tags: bool) {
    let mut octx = format::output(path).unwrap();
    let global = octx.format().flags().contains(format::Flags::GLOBAL_HEADER);
    let mut video = vcodec.map(|vcodec| {
        let mut vg = graph(
            "buffersink",
            "testsrc2=size=320x240:rate=15:duration=1,format=yuv420p",
        );
        let vtb = vg.get("out").unwrap().sink().time_base();
        let vc = encoder::find_by_name(vcodec).unwrap_or_else(|| panic!("{vcodec} missing"));
        let mut vost = octx.add_stream(vc).unwrap();
        let mut venc = codec::context::Context::new_with_codec(vc)
            .encoder()
            .video()
            .unwrap();
        venc.set_width(320);
        venc.set_height(240);
        venc.set_format(format::Pixel::YUV420P);
        venc.set_time_base(vtb);
        venc.set_frame_rate(Some(Rational(15, 1)));
        if global {
            venc.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        let mut o = Dictionary::new();
        if vcodec == "libvpx-vp9" {
            o.set("deadline", "realtime");
            o.set("cpu-used", "8");
        }
        let venc = venc.open_with(o).unwrap();
        vost.set_parameters(&venc);
        (vg, vtb, venc, vost.index())
    });

    let mut audio = audio.map(|(acodec, rate)| {
    let (afmt, sfmt) = if acodec == "aac" || acodec == "libmp3lame" {
        ("fltp", format::Sample::F32(format::sample::Type::Planar))
    } else {
        ("s16", format::Sample::I16(format::sample::Type::Packed))
    };
    let mut ag = graph(
        "abuffersink",
        &format!("sine=frequency=440:sample_rate={rate}:duration=1,aformat=sample_fmts={afmt}:channel_layouts=stereo"),
    );
    let ac = encoder::find_by_name(acodec).unwrap_or_else(|| panic!("{acodec} missing"));
    let mut aost = octx.add_stream(ac).unwrap();
    let mut aenc = codec::context::Context::new_with_codec(ac)
        .encoder()
        .audio()
        .unwrap();
    aenc.set_rate(rate);
    aenc.set_channel_layout(ffmpeg::ChannelLayout::STEREO);
    aenc.set_format(sfmt);
    aenc.set_bit_rate(96_000);
    aenc.set_time_base(Rational(1, rate));
    if global {
        aenc.set_flags(codec::Flags::GLOBAL_HEADER);
    }
    let aenc = aenc.open_as(ac).unwrap();
    aost.set_parameters(&aenc);
    if aenc.frame_size() > 0 {
        ag.get("out")
            .unwrap()
            .sink()
            .set_frame_size(aenc.frame_size());
    }
    (ag, aenc, aost.index(), rate)
    });

    if tags {
        let mut md = Dictionary::new();
        md.set("title", "Secret holiday");
        md.set("location", LOCATION);
        octx.set_metadata(md);
    }
    octx.write_header().unwrap();

    if let Some((vg, vtb, venc, vidx)) = video.as_mut() {
        let mut vf = frame::Video::empty();
        while vg.get("out").unwrap().sink().frame(&mut vf).is_ok() {
            vf.set_kind(ffmpeg::picture::Type::None);
            venc.send_frame(&vf).unwrap();
            flush(venc, &mut octx, *vidx, *vtb);
        }
        venc.send_eof().unwrap();
        flush(venc, &mut octx, *vidx, *vtb);
    }

    if let Some((ag, aenc, aidx, rate)) = audio.as_mut() {
        let mut af = frame::Audio::empty();
        while ag.get("out").unwrap().sink().frame(&mut af).is_ok() {
            aenc.send_frame(&af).unwrap();
            flush(aenc, &mut octx, *aidx, Rational(1, *rate));
        }
        aenc.send_eof().unwrap();
        flush(aenc, &mut octx, *aidx, Rational(1, *rate));
    }
    octx.write_trailer().unwrap();
}

/// Clips in the input containers the app must read.
fn clips(dir: &Path) -> Vec<std::path::PathBuf> {
    // FFmpeg's LGPL build has no H.264/HEVC encoder, so MP4/MOV use MPEG-4 + AAC; the
    // decode path (demuxer, decoder, filters) is the same for phone clips.
    [
        ("a.mp4", "mpeg4", "aac"),
        ("b.mov", "mpeg4", "aac"),
        ("c.mkv", "libvpx-vp9", "libopus"),
        ("d.webm", "libvpx-vp9", "libopus"),
    ]
    .into_iter()
    .map(|(name, v, a)| {
        let p = dir.join(name);
        make_clip(&p, v, a, true);
        p
    })
    .collect()
}

fn job(input: &Path, output: &Path, f: VideoFormat, options: ConvertOptions) -> Job {
    Job {
        input: input.into(),
        output: output.into(),
        format: OutputFormat::Video(f),
        options,
    }
}

fn run(j: &Job) -> morph_core::Result<()> {
    convert(j, &|_| {}, &AtomicBool::new(false))
}

struct Info {
    container: String,
    video: (codec::Id, u32, u32),
    audio: Option<codec::Id>,
    meta: Vec<(String, String)>,
}

fn probe(p: &Path) -> Info {
    let ictx = format::input(p).unwrap();
    let v = ictx.streams().best(media::Type::Video).unwrap();
    let vd = codec::context::Context::from_parameters(v.parameters())
        .unwrap()
        .decoder()
        .video()
        .unwrap();
    Info {
        container: ictx.format().name().to_string(),
        video: (v.parameters().id(), vd.width(), vd.height()),
        audio: ictx
            .streams()
            .best(media::Type::Audio)
            .map(|s| s.parameters().id()),
        meta: ictx
            .metadata()
            .iter()
            .map(|(k, v)| (k.to_lowercase(), v.to_string()))
            .collect(),
    }
}

#[test]
fn every_input_container_converts_to_vp9_and_av1() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    for input in clips(dir.path()) {
        for (f, id) in [
            (VideoFormat::WebmVp9, codec::Id::VP9),
            (VideoFormat::WebmAv1, codec::Id::AV1),
        ] {
            let out = dir.path().join(format!(
                "{}.{:?}.webm",
                input.file_name().unwrap().to_string_lossy(),
                f
            ));
            run(&job(&input, &out, f, ConvertOptions::default())).unwrap();
            let i = probe(&out);
            assert_eq!(i.video.0, id, "{input:?}");
            assert_eq!((i.video.1, i.video.2), (320, 240));
            assert_eq!(i.audio, Some(codec::Id::OPUS));
            assert!(i.container.contains("webm"));
        }
    }
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".morph-part"))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn resize_keeps_aspect_ratio_with_even_sides_and_bitrate_overrides_crf() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    make_clip(&input, "libvpx-vp9", "libopus", false);
    let mut opts = ConvertOptions {
        resize: Some(Resize::Fit {
            max_w: 161,
            max_h: 1000,
        }),
        ..Default::default()
    };
    let out = dir.path().join("fit.webm");
    run(&job(&input, &out, VideoFormat::WebmVp9, opts.clone())).unwrap();
    assert_eq!((probe(&out).video.1, probe(&out).video.2), (160, 120));
    opts.resize = Some(Resize::Percent(25));
    opts.video_bitrate_kbps = Some(200);
    let out = dir.path().join("pct.webm");
    run(&job(&input, &out, VideoFormat::WebmVp9, opts)).unwrap();
    assert_eq!((probe(&out).video.1, probe(&out).video.2), (80, 60));
}

#[test]
fn remux_copies_streams_without_reencoding() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    make_clip(&input, "mpeg4", "aac", false);
    let out = dir.path().join("out.mkv");
    run(&job(
        &input,
        &out,
        VideoFormat::MkvRemux,
        ConvertOptions::default(),
    ))
    .unwrap();
    let i = probe(&out);
    assert!(i.container.contains("matroska"));
    assert_eq!(i.video.0, codec::Id::MPEG4);
    assert_eq!(i.audio, Some(codec::Id::AAC));
}

#[test]
fn metadata_strip_drops_location_and_keep_copies_it() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    make_clip(&input, "mpeg4", "aac", true);
    assert!(probe(&input).meta.iter().any(|(k, _)| k == "location"));
    for (f, ext) in [
        (VideoFormat::MkvRemux, "mkv"),
        (VideoFormat::WebmVp9, "webm"),
    ] {
        for (m, kept) in [(Metadata::Strip, false), (Metadata::Keep, true)] {
            let out = dir.path().join(format!("{m:?}.{ext}"));
            let o = ConvertOptions {
                metadata: m,
                ..Default::default()
            };
            run(&job(&input, &out, f, o)).unwrap();
            let meta = probe(&out).meta;
            let has = |key: &str| {
                meta.iter()
                    .any(|(k, v)| k == key && (key != "location" || v.contains("48.8584")))
            };
            assert_eq!(has("location"), kept, "{f:?} {m:?}: {meta:?}");
            assert_eq!(has("title"), kept, "{f:?} {m:?}: {meta:?}");
        }
    }
}

#[test]
fn progress_is_monotonic_and_ends_at_one() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.webm");
    make_clip(&input, "libvpx-vp9", "libopus", false);
    let seen = Mutex::new(Vec::new());
    let out = dir.path().join("out.mkv");
    let j = job(
        &input,
        &out,
        VideoFormat::MkvRemux,
        ConvertOptions::default(),
    );
    convert(
        &j,
        &|p| seen.lock().unwrap().push(p),
        &AtomicBool::new(false),
    )
    .unwrap();
    let seen = seen.into_inner().unwrap();
    assert!(seen.len() > 2, "{seen:?}");
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
    assert_eq!(*seen.last().unwrap(), 1.0);
}

#[test]
fn cancel_stops_and_leaves_no_file() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    make_clip(&input, "mpeg4", "aac", false);
    for f in [VideoFormat::WebmVp9, VideoFormat::MkvRemux] {
        let out = dir.path().join(format!("c.{}", f.extension()));
        // Cancelled from the first progress report, i.e. mid-conversion.
        let cancel = AtomicBool::new(false);
        let r = convert(
            &job(&input, &out, f, ConvertOptions::default()),
            &|_| cancel.store(true, Ordering::Relaxed),
            &cancel,
        );
        assert!(matches!(r, Err(Error::Cancelled)), "{f:?}: {r:?}");
        assert!(!out.exists());
    }
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "only the input remains"
    );
}

#[test]
fn failure_leaves_no_partial_output() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("bad.mp4");
    std::fs::write(&input, b"not a video").unwrap();
    let out = dir.path().join("out.webm");
    assert!(run(&job(
        &input,
        &out,
        VideoFormat::WebmVp9,
        ConvertOptions::default()
    ))
    .is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn gif_is_capped_to_480_wide_without_audio_and_loops() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    make_clip(&input, "mpeg4", "aac", false);
    let out = dir.path().join("out.gif");
    run(&job(
        &input,
        &out,
        VideoFormat::Gif,
        ConvertOptions::default(),
    ))
    .unwrap();
    let i = probe(&out);
    assert_eq!(i.video.0, codec::Id::GIF);
    assert_eq!((i.video.1, i.video.2), (320, 240)); // already under the cap
    assert_eq!(i.audio, None);
    // NETSCAPE2.0 loop extension, count 0 = forever.
    let bytes = std::fs::read(&out).unwrap();
    let at = bytes
        .windows(11)
        .position(|w| w == b"NETSCAPE2.0")
        .expect("loop extension");
    assert_eq!(&bytes[at + 11..at + 16], &[3, 1, 0, 0, 0]);
    let out = dir.path().join("small.gif");
    let o = ConvertOptions {
        resize: Some(Resize::Percent(50)),
        ..Default::default()
    };
    run(&job(&input, &out, VideoFormat::Gif, o)).unwrap();
    assert_eq!((probe(&out).video.1, probe(&out).video.2), (160, 120));
}

#[test]
fn mp4_h264_uses_the_system_encoder_or_reports_it_missing() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    make_clip(&input, "libvpx-vp9", "libopus", false);
    let out = dir.path().join("out.mp4");
    let r = run(&job(
        &input,
        &out,
        VideoFormat::Mp4H264,
        ConvertOptions {
            resize: Some(Resize::Fit {
                max_w: 161,
                max_h: 1000,
            }),
            ..Default::default()
        },
    ));
    if !morph_core::video::h264_available() {
        let e = r.unwrap_err().to_string();
        assert!(e.contains("no system H.264 encoder available"), "{e}");
        assert!(!out.exists());
        eprintln!("no system H.264 encoder: MP4 output test skipped");
        return;
    }
    r.unwrap();
    let i = probe(&out);
    assert_eq!(i.video.0, codec::Id::H264);
    assert_eq!((i.video.1, i.video.2), (160, 120));
    assert_eq!(i.audio, Some(codec::Id::AAC));
    assert!(i.container.contains("mp4"));
    // +faststart: moov precedes mdat.
    let b = std::fs::read(&out).unwrap();
    let pos = |t: &[u8]| b.windows(4).position(|w| w == t).unwrap();
    assert!(pos(b"moov") < pos(b"mdat"));
}

fn audio_job(input: &Path, output: &Path, f: AudioFormat, options: ConvertOptions) -> Job {
    Job {
        input: input.into(),
        output: output.into(),
        format: OutputFormat::Audio(f),
        options,
    }
}

struct AudioInfo {
    container: String,
    has_video: bool,
    audio: codec::Id,
    sample_rate: i32,
    /// File and audio stream tags together (Ogg keeps them on the stream).
    meta: Vec<(String, String)>,
}

fn probe_audio(p: &Path) -> AudioInfo {
    let ictx = format::input(p).unwrap();
    let a = ictx
        .streams()
        .best(media::Type::Audio)
        .expect("audio stream");
    AudioInfo {
        container: ictx.format().name().to_string(),
        has_video: ictx.streams().best(media::Type::Video).is_some(),
        audio: a.parameters().id(),
        sample_rate: unsafe { (*a.parameters().as_ptr()).sample_rate },
        meta: ictx
            .metadata()
            .iter()
            .chain(a.metadata().iter())
            .map(|(k, v)| (k.to_lowercase(), v.to_string()))
            .collect(),
    }
}

const AUDIO_OUTPUTS: [(AudioFormat, codec::Id, &str); 5] = [
    (AudioFormat::M4aAac, codec::Id::AAC, "mp4"),
    (AudioFormat::Opus, codec::Id::OPUS, "ogg"),
    (AudioFormat::Mp3, codec::Id::MP3, "mp3"),
    (AudioFormat::Wav, codec::Id::PCM_S16LE, "wav"),
    (AudioFormat::Flac, codec::Id::FLAC, "flac"),
];

/// Lossless outputs keep the source sample rate; the others are resampled to 48 kHz.
fn expected_rate(f: AudioFormat, source: i32) -> i32 {
    match f {
        AudioFormat::Wav | AudioFormat::Flac => source,
        _ => 48_000,
    }
}

fn no_leftovers(dir: &Path) {
    let parts: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".morph-part"))
        .collect();
    assert!(parts.is_empty(), "{parts:?}");
}

#[test]
fn video_converts_to_audio_only() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    for input in clips(dir.path()) {
        for (f, id, container) in AUDIO_OUTPUTS {
            let name = input.file_name().unwrap().to_string_lossy();
            let out = dir.path().join(format!("{name}.{}", f.extension()));
            run(&audio_job(&input, &out, f, ConvertOptions::default())).unwrap();
            let i = probe_audio(&out);
            assert_eq!(i.audio, id, "{input:?} {f:?}");
            assert!(!i.has_video, "{input:?} {f:?}");
            assert!(i.container.contains(container), "{}", i.container);
            assert_eq!(detect_input(&out).unwrap(), InputKind::Audio);
        }
    }
    no_leftovers(dir.path());
}

#[test]
fn audio_files_convert_to_every_audio_format() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, acodec) in [
        ("in.wav", "pcm_s16le"),
        ("in.flac", "flac"),
        ("in.m4a", "aac"),
        ("in.mp3", "libmp3lame"),
    ] {
        let input = dir.path().join(name);
        make_media(&input, None, Some((acodec, 44_100)), false);
        assert_eq!(detect_input(&input).unwrap(), InputKind::Audio, "{name}");
        for (f, id, container) in AUDIO_OUTPUTS {
            let out = dir.path().join(format!("{name}.{}", f.extension()));
            run(&audio_job(&input, &out, f, ConvertOptions::default())).unwrap();
            let i = probe_audio(&out);
            assert_eq!(i.audio, id, "{name} {f:?}");
            assert_eq!(i.sample_rate, expected_rate(f, 44_100), "{name} {f:?}");
            assert!(i.container.contains(container), "{}", i.container);
        }
    }
    no_leftovers(dir.path());
}

#[test]
fn video_without_audio_reports_it_and_leaves_no_file() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("silent.mkv");
    make_media(&input, Some("libvpx-vp9"), None, false);
    for (f, _, _) in AUDIO_OUTPUTS {
        let out = dir.path().join(format!("out.{}", f.extension()));
        let e = run(&audio_job(&input, &out, f, ConvertOptions::default()))
            .unwrap_err()
            .to_string();
        assert!(e.contains("this file has no audio track"), "{e}");
        assert!(!out.exists());
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn audio_metadata_follows_the_policy() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    make_clip(&input, "mpeg4", "aac", true);
    for (f, _, _) in AUDIO_OUTPUTS {
        for (m, kept) in [(Metadata::Strip, false), (Metadata::Keep, true)] {
            let out = dir.path().join(format!("{m:?}.{}", f.extension()));
            let o = ConvertOptions {
                metadata: m,
                ..Default::default()
            };
            run(&audio_job(&input, &out, f, o)).unwrap();
            let meta = probe_audio(&out).meta;
            let has = meta
                .iter()
                .any(|(k, v)| k == "title" && v == "Secret holiday");
            assert_eq!(has, kept, "{f:?} {m:?}: {meta:?}");
        }
    }
}

#[test]
fn audio_progress_and_cancel() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.webm");
    make_clip(&input, "libvpx-vp9", "libopus", false);
    for (f, _, _) in AUDIO_OUTPUTS {
        let out = dir.path().join(format!("p.{}", f.extension()));
        let seen = Mutex::new(Vec::new());
        let j = audio_job(&input, &out, f, ConvertOptions::default());
        convert(
            &j,
            &|p| seen.lock().unwrap().push(p),
            &AtomicBool::new(false),
        )
        .unwrap();
        let seen = seen.into_inner().unwrap();
        assert!(seen.len() > 2, "{seen:?}");
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
        assert_eq!(*seen.last().unwrap(), 1.0);

        let out = dir.path().join(format!("c.{}", f.extension()));
        let cancel = AtomicBool::new(false);
        let r = convert(
            &audio_job(&input, &out, f, ConvertOptions::default()),
            &|_| cancel.store(true, Ordering::Relaxed),
            &cancel,
        );
        assert!(matches!(r, Err(Error::Cancelled)), "{f:?}: {r:?}");
        assert!(!out.exists());
    }
    no_leftovers(dir.path());
}

/// RMS of the whole audio track of `p`, decoded by the preview (mono, 48 kHz) with `eq` applied.
fn audio_rms(p: &Path, eq: Equalizer) -> f64 {
    let mut pv = Preview::open(p, 48_000, 1).unwrap();
    pv.set_equalizer(eq).unwrap();
    let (mut sum, mut n) = (0.0, 0usize);
    while let Some(c) = pv.next().unwrap() {
        if let Chunk::Audio { samples, .. } = c {
            sum += samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>();
            n += samples.len();
        }
    }
    assert!(n > 40_000, "{p:?}: only {n} samples");
    (sum / n as f64).sqrt()
}

/// +12 dB on the 500 Hz band, around the clips' 440 Hz tone.
fn boost() -> Equalizer {
    let mut e = Equalizer::default();
    e.gains_db[4] = 12.0;
    e
}

fn with_eq(equalizer: Equalizer) -> ConvertOptions {
    ConvertOptions {
        equalizer,
        ..Default::default()
    }
}

#[test]
fn equalizer_changes_the_output_audio_and_flat_leaves_it() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let flat = Equalizer::default();
    let wav = dir.path().join("in.wav");
    make_media(&wav, None, Some(("pcm_s16le", 48_000)), false);
    let source = audio_rms(&wav, flat);

    let out = dir.path().join("flat.wav");
    run(&audio_job(&wav, &out, AudioFormat::Wav, with_eq(flat))).unwrap();
    assert!((audio_rms(&out, flat) / source - 1.0).abs() < 1e-4);

    let out = dir.path().join("eq.wav");
    run(&audio_job(&wav, &out, AudioFormat::Wav, with_eq(boost()))).unwrap();
    let boosted = audio_rms(&out, flat);
    assert!(boosted / source > 2.5, "{boosted} vs {source}");
    // The preview with the same equalizer sounds like the output.
    let previewed = audio_rms(&wav, boost());
    assert!(
        (previewed / boosted - 1.0).abs() < 0.02,
        "{previewed} vs {boosted}"
    );
    // +24 dB on a -18 dBFS tone would reach 2.0: the limiter keeps it under full scale.
    // (Stereo as the source: a mono downmix after the limiter may sum both channels.)
    let loud = Equalizer {
        gains_db: [12.0; 10],
        volume_db: 12.0,
        ..Equalizer::default()
    };
    let mut pv = Preview::open(&wav, 48_000, 2).unwrap();
    pv.set_equalizer(loud).unwrap();
    let mut peak = 0.0f32;
    while let Some(c) = pv.next().unwrap() {
        if let Chunk::Audio { samples, .. } = c {
            peak = samples.iter().fold(peak, |m, s| m.max(s.abs()));
        }
    }
    assert!((0.5..=1.0).contains(&peak), "{peak}");

    // Video outputs carry the equalized audio too.
    let clip = dir.path().join("in.mp4");
    make_clip(&clip, "mpeg4", "aac", false);
    let rms = |eq, name: &str| {
        let out = dir.path().join(name);
        run(&job(&clip, &out, VideoFormat::WebmVp9, with_eq(eq))).unwrap();
        audio_rms(&out, flat)
    };
    let (plain, eq) = (rms(flat, "flat.webm"), rms(boost(), "eq.webm"));
    assert!(eq / plain > 2.5, "{eq} vs {plain}");
}

#[test]
fn mkv_remux_with_equalizer_copies_video_and_reencodes_audio() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    make_clip(&input, "mpeg4", "aac", false);
    let flat = dir.path().join("flat.mkv");
    run(&job(
        &input,
        &flat,
        VideoFormat::MkvRemux,
        with_eq(Equalizer::default()),
    ))
    .unwrap();
    assert_eq!(probe(&flat).audio, Some(codec::Id::AAC));
    let out = dir.path().join("eq.mkv");
    run(&job(&input, &out, VideoFormat::MkvRemux, with_eq(boost()))).unwrap();
    let i = probe(&out);
    assert!(i.container.contains("matroska"));
    assert_eq!(i.video, (codec::Id::MPEG4, 320, 240));
    assert_eq!(i.audio, Some(codec::Id::OPUS));
    let (eq, plain) = (
        audio_rms(&out, Equalizer::default()),
        audio_rms(&flat, Equalizer::default()),
    );
    assert!(eq / plain > 2.5, "{eq} vs {plain}");
}

#[test]
fn preview_decodes_seeks_and_equalizes() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    make_clip(&input, "libvpx-vp9", "libopus", false);
    let mut pv = Preview::open(&input, 44_100, 2).unwrap();
    let info = pv.info();
    assert!(info.has_video && info.has_audio, "{info:?}");
    assert_eq!((info.width, info.height), (320, 240));
    assert!((info.duration_secs - 1.0).abs() < 0.1, "{info:?}");

    let (mut frames, mut samples) = (0, 0);
    let mut last_video = -1.0;
    while let Some(c) = pv.next().unwrap() {
        match c {
            Chunk::Video {
                pts_secs,
                width,
                height,
                rgba,
            } => {
                assert_eq!((width, height), (320, 240));
                assert_eq!(rgba.len(), 320 * 240 * 4);
                assert!(pts_secs > last_video, "{pts_secs} after {last_video}");
                last_video = pts_secs;
                frames += 1;
            }
            Chunk::Audio { samples: s, .. } => {
                assert_eq!(s.len() % 2, 0);
                samples += s.len() / 2;
            }
        }
    }
    assert_eq!(frames, 15);
    // 1 s at 44.1 kHz, give or take the codec's padding.
    assert!((40_000..50_000).contains(&samples), "{samples}");
    assert_eq!(pv.next().unwrap(), None);

    pv.seek(0.5).unwrap();
    pv.set_equalizer(boost()).unwrap();
    assert_eq!(pv.equalizer(), boost());
    let mut seen = (false, false);
    while let Some(c) = pv.next().unwrap() {
        match c {
            Chunk::Video { pts_secs, .. } => {
                assert!(pts_secs >= 0.49, "{pts_secs}");
                seen.0 = true;
            }
            Chunk::Audio { pts_secs, .. } => {
                assert!(pts_secs >= 0.45, "{pts_secs}");
                seen.1 = true;
            }
        }
    }
    assert_eq!(seen, (true, true));

    let wav = dir.path().join("in.wav");
    make_media(&wav, None, Some(("pcm_s16le", 48_000)), false);
    let info = Preview::open(&wav, 48_000, 2).unwrap().info();
    assert!(
        !info.has_video && info.has_audio && info.width == 0,
        "{info:?}"
    );
}

/// Replaces the ID3 tag of the MP3 at `p` with one holding a PNG cover (APIC frame, ID3v2.3).
fn add_png_cover(p: &Path) {
    let mp3 = std::fs::read(p).unwrap();
    let syncsafe = |b: &[u8]| {
        b.iter()
            .fold(0usize, |n, &x| n << 7 | usize::from(x & 0x7F))
    };
    let audio = if mp3.starts_with(b"ID3") {
        &mp3[10 + syncsafe(&mp3[6..10])..]
    } else {
        &mp3[..]
    };
    let mut apic = vec![0u8]; // Latin-1 text
    apic.extend_from_slice(b"image/png\0\x03\0"); // MIME, front cover, no description
    apic.extend_from_slice(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x10\0\0\0\x10\x08\x02\0\0\0");
    let mut frame = b"APIC".to_vec();
    frame.extend_from_slice(&(apic.len() as u32).to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&apic);
    let n = frame.len();
    let mut out = b"ID3\x03\0\0".to_vec();
    out.extend((0..4).rev().map(|i| ((n >> (7 * i)) & 0x7F) as u8));
    out.extend_from_slice(&frame);
    out.extend_from_slice(audio);
    std::fs::write(p, out).unwrap();
}

#[test]
fn preview_treats_cover_art_as_audio_only() {
    ffmpeg::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mp3 = dir.path().join("song.mp3");
    make_media(&mp3, None, Some(("libmp3lame", 44_100)), false);
    add_png_cover(&mp3);
    let ictx = format::input(&mp3).unwrap();
    let cover = ictx
        .streams()
        .best(media::Type::Video)
        .expect("cover stream");
    assert!(cover
        .disposition()
        .contains(format::stream::Disposition::ATTACHED_PIC));
    drop(ictx);

    let mut pv = Preview::open(&mp3, 48_000, 2).unwrap();
    let info = pv.info();
    assert!(!info.has_video && info.has_audio, "{info:?}");
    assert_eq!((info.width, info.height), (0, 0));
    let mut audio = 0;
    while let Some(c) = pv.next().unwrap() {
        assert!(matches!(c, Chunk::Audio { .. }), "{c:?}");
        audio += 1;
    }
    assert!(audio > 10, "{audio}");
}
