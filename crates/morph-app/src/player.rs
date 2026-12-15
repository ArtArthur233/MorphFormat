//! Preview player of one video or audio file, and its equalizer panel.
//!
//! A background thread decodes the file (`Preview`) a little ahead of the clock; the sound goes
//! to the default output device through cpal, and the video frame shown is the one whose time
//! matches the sound played. Without sound (no audio track, no device) a wall clock runs.

use super::{card, kind_badge, pal, ACCENT};
use crate::queue::Item;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use morph_core::video::preview::{Chunk, Preview, PreviewInfo};
use morph_core::{Equalizer, InputKind, OutputFormat, VideoFormat, EQ_BANDS_HZ, EQ_MAX_DB};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How far ahead of the clock the decoder keeps each stream (seconds).
const LEAD: f64 = 0.25;

/// Sound older than the clock by more than this is skipped (seeks, the wall clock handing
/// back to the sound). Below it, the gap is rounding of chunk times: every sample plays.
const LATE: f64 = 0.01;

/// How much further one stream may run ahead while the other catches up: files often store
/// each stream in chunks of about a second. Bounds memory when a stream ends early.
const MAX_SKEW: f64 = 1.0;

struct Frame {
    pts: f64,
    size: [usize; 2],
    rgba: Vec<u8>,
}

/// Playback state shared by the UI, the decoder thread and the audio callback.
#[derive(Default)]
struct State {
    /// Audio chunks not played yet (pts, interleaved samples), and samples of the first played.
    audio: VecDeque<(f64, Vec<f32>)>,
    played: usize,
    /// Video frames decoded ahead of the clock.
    video: VecDeque<Frame>,
    /// Position (s): of the last sample sent to the device, or of the wall clock at `since`.
    pos: f64,
    /// Set while the wall clock runs: no audio output, or no audio left to play.
    since: Option<Instant>,
    playing: bool,
    /// Sound goes to a device (the file has audio and the stream works).
    audio_out: bool,
    /// The decoder waits: far enough ahead, or at the end of the file.
    idle: bool,
    eof: bool,
    /// Show the next frame whatever its time (after opening or seeking, even paused).
    show_next: bool,
    error: Option<String>,
    device_lost: bool,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    fn clock(&self) -> f64 {
        match self.since {
            Some(t) => self.pos + t.elapsed().as_secs_f64(),
            None => self.pos,
        }
    }

    /// Runs the wall clock when nothing else drives it; hands back to the audio when it comes.
    fn update_clock(&mut self) {
        let wall =
            !self.audio_out || (self.audio.is_empty() && (self.idle || self.since.is_some()));
        if !self.playing {
            return; // `since` is None while paused
        }
        if wall && self.since.is_none() {
            self.since = Some(Instant::now());
        } else if !wall && self.since.is_some() {
            self.pos = self.clock();
            self.since = None;
        }
    }

    fn set_playing(&mut self, playing: bool) {
        self.pos = self.clock();
        self.since = None;
        self.playing = playing;
        self.update_clock();
    }

    /// Empties the buffers and restarts the clock at `t` (seek).
    fn reset(&mut self, t: f64) {
        self.audio.clear();
        self.played = 0;
        self.video.clear();
        self.pos = t;
        self.since = None;
        self.idle = false;
        self.eof = false;
        self.show_next = true;
        self.update_clock();
    }

    fn ended(&self) -> bool {
        self.eof && self.audio.is_empty() && self.video.is_empty()
    }

    /// Audio callback: copies queued samples to `out` (silence when paused or starved) and
    /// moves the clock to the end of what was copied.
    fn play_into<T: cpal::FromSample<f32>>(&mut self, out: &mut [T], channels: usize, rate: f64) {
        self.update_clock();
        let mut i = 0;
        while self.playing && self.since.is_none() && i < out.len() {
            let Some((pts, chunk)) = self.audio.front() else {
                break;
            };
            let late = self.pos - pts;
            if self.played == 0 && late > LATE {
                // Really older than the clock (after a seek, or the wall clock handing back).
                let skip = (late * rate).ceil() as usize * channels;
                if skip >= chunk.len() {
                    self.audio.pop_front(); // all of it: the clock stays where it is
                    continue;
                }
                self.played = skip;
            }
            let n = (chunk.len() - self.played).min(out.len() - i);
            for (o, v) in out[i..i + n].iter_mut().zip(&chunk[self.played..]) {
                *o = T::from_sample_(*v);
            }
            i += n;
            self.played += n;
            // Never back: chunk times may be rounded (1 ms time bases) and overlap slightly.
            self.pos = self.pos.max(pts + (self.played / channels) as f64 / rate);
            if self.played == chunk.len() {
                self.audio.pop_front();
                self.played = 0;
            }
        }
        for o in &mut out[i..] {
            *o = T::from_sample_(0.0);
        }
    }
}

enum Cmd {
    Seek(f64),
    Eq(Equalizer),
}

/// A file being previewed. Dropping it stops the sound and the decoder thread.
pub struct Player {
    /// Queue item previewed.
    pub id: u64,
    info: PreviewInfo,
    /// Why there is no sound, if the file has some.
    audio_note: Option<String>,
    state: Arc<Mutex<State>>,
    tx: Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
    stream: Option<cpal::Stream>,
    texture: Option<egui::TextureHandle>,
}

impl Player {
    /// Opens `path` paused on its first frame, its sound equalized with `eq`.
    pub fn open(
        ctx: &egui::Context,
        id: u64,
        path: &Path,
        eq: Equalizer,
    ) -> Result<Player, String> {
        let device = output_device();
        let (rate, channels) = device
            .as_ref()
            .map_or((48_000, 2), |(_, c)| (c.sample_rate(), c.channels()));
        let mut preview = Preview::open(path, rate, channels).map_err(|e| e.to_string())?;
        preview.set_equalizer(eq).map_err(|e| e.to_string())?;
        let info = preview.info();
        let state = Arc::new(Mutex::new(State {
            show_next: true,
            ..State::default()
        }));
        let mut audio_note = None;
        let mut stream = None;
        if info.has_audio {
            match device.and_then(|(d, c)| start_stream(&d, c, state.clone())) {
                Ok(s) => stream = Some(s),
                Err(e) => audio_note = Some(format!("No sound: {e}. The picture still plays.")),
            }
        }
        lock(&state).audio_out = stream.is_some();
        let (tx, rx) = channel();
        let (st, ctx) = (state.clone(), ctx.clone());
        let thread = std::thread::spawn(move || decode(preview, &st, &rx, &ctx));
        Ok(Player {
            id,
            info,
            audio_note,
            state,
            tx,
            thread: Some(thread),
            stream,
            texture: None,
        })
    }

    pub fn set_equalizer(&self, eq: Equalizer) {
        let _ = self.tx.send(Cmd::Eq(eq));
    }

    fn seek(&self, t: f64) {
        lock(&self.state).reset(t);
        let _ = self.tx.send(Cmd::Seek(t));
    }

    pub fn toggle(&self) {
        let (playing, ended) = {
            let s = lock(&self.state);
            (s.playing, s.ended())
        };
        if !playing && ended {
            self.seek(0.0);
        }
        lock(&self.state).set_playing(!playing);
    }

    /// Advances to the frame matching the clock; returns (position, playing, error).
    fn update(&mut self, ctx: &egui::Context) -> (f64, bool, Option<String>) {
        let (frame, pos, playing, error) = {
            let mut s = lock(&self.state);
            s.update_clock();
            let now = s.clock();
            let mut frame = None;
            if s.show_next && !s.video.is_empty() {
                s.show_next = false;
                frame = s.video.pop_front();
            }
            while s.video.front().is_some_and(|f| f.pts <= now) {
                frame = s.video.pop_front();
            }
            if s.playing && s.ended() {
                s.set_playing(false);
                if self.info.duration_secs > 0.0 {
                    s.pos = self.info.duration_secs;
                }
            }
            if s.playing {
                ctx.request_repaint();
            }
            let mut error = s.error.clone();
            if s.device_lost {
                error = Some("The audio device stopped: the sound is off.".into());
            }
            (frame, s.clock(), s.playing, error)
        };
        if let Some(f) = frame {
            let img = egui::ColorImage::from_rgba_unmultiplied(f.size, &f.rgba);
            match &mut self.texture {
                Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                None => {
                    self.texture =
                        Some(ctx.load_texture("preview", img, egui::TextureOptions::LINEAR))
                }
            }
        }
        let end = self.info.duration_secs;
        (if end > 0.0 { pos.min(end) } else { pos }, playing, error)
    }

    /// The preview card: header, picture, equalizer, then play/pause and the timeline.
    /// `target` is the item's output format. Returns true when the user closes it.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        item: &mut Item,
        target: OutputFormat,
        collapsed: &mut bool,
    ) -> bool {
        let (pos, playing, error) = self.update(ui.ctx());
        let mut close = false;
        card(ui, |ui| {
            ui.horizontal(|ui| {
                kind_badge(ui, item.kind, 28.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let x = egui::Button::new("✕")
                        .frame(false)
                        .min_size(egui::vec2(28.0, 28.0));
                    close = ui.add(x).on_hover_text("Close the preview").clicked();
                    let (glyph, tip) = if *collapsed {
                        ("▾", "Show the picture and the equalizer")
                    } else {
                        ("▴", "Hide the picture and the equalizer")
                    };
                    // Monospace: Hack has these triangles, the UI font does not.
                    let glyph = egui::RichText::new(glyph).monospace().size(18.0);
                    let fold = egui::Button::new(glyph)
                        .frame(false)
                        .min_size(egui::vec2(28.0, 28.0));
                    if ui.add(fold).on_hover_text(tip).clicked() {
                        *collapsed = !*collapsed;
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let name = item.path.file_name().unwrap_or_default().to_string_lossy();
                        ui.add(egui::Label::new(egui::RichText::new(name).strong()).truncate());
                    });
                });
            });
            if !*collapsed {
                ui.add_space(4.0);
                // Shorter sliders in a short window, so the file list keeps some room.
                let slider_h = (ui.ctx().content_rect().height() * 0.42 - 170.0).clamp(70.0, 140.0);
                ui.horizontal_top(|ui| {
                    let eq_w = 330.0;
                    let screen_w = (ui.available_width() - eq_w - 16.0).max(100.0);
                    self.screen(ui, egui::vec2(screen_w, slider_h + 64.0), item.kind);
                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        if eq_ui(ui, &mut item.eq, slider_h, target) {
                            self.set_equalizer(item.eq);
                        }
                    });
                });
                let p = pal(ui.visuals().dark_mode);
                for (note, color) in [(&self.audio_note, p.weak), (&error, p.error)] {
                    if let Some(n) = note {
                        ui.label(egui::RichText::new(n).small().color(color));
                    }
                }
            }
            ui.add_space(2.0);
            self.transport(ui, pos, playing);
        });
        close
    }

    /// Video frame letterboxed in `size`, or the kind's symbol for audio files.
    fn screen(&self, ui: &mut egui::Ui, size: egui::Vec2, kind: InputKind) {
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let p = pal(ui.visuals().dark_mode);
        if !self.info.has_video {
            ui.painter().rect_filled(rect, 8.0, p.stripe);
            let badge = egui::Rect::from_center_size(rect.center(), egui::vec2(56.0, 56.0));
            // A child Ui: `put` would move this row's cursor back over the screen.
            kind_badge(
                &mut ui.new_child(egui::UiBuilder::new().max_rect(badge)),
                kind,
                56.0,
            );
            return;
        }
        ui.painter().rect_filled(rect, 8.0, egui::Color32::BLACK);
        if let Some(t) = &self.texture {
            let [w, h] = t.size().map(|v| v as f32);
            let scale = (rect.width() / w).min(rect.height() / h);
            let img = egui::Rect::from_center_size(rect.center(), egui::vec2(w, h) * scale);
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            ui.painter().image(t.id(), img, uv, egui::Color32::WHITE);
        }
    }

    /// Play/pause, the seekable timeline and "current / duration".
    fn transport(&self, ui: &mut egui::Ui, pos: f64, playing: bool) {
        ui.horizontal(|ui| {
            let tip = if playing { "Pause" } else { "Play" };
            let play = egui::Button::new("")
                .fill(ACCENT)
                .min_size(egui::vec2(36.0, 30.0));
            let r = ui.add(play);
            r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tip));
            // Painted: the bundled fonts have no pause symbol.
            let (c, white) = (r.rect.center(), egui::Color32::WHITE);
            if playing {
                for dx in [-3.5, 3.5] {
                    let bar = egui::Rect::from_center_size(
                        c + egui::vec2(dx, 0.0),
                        egui::vec2(4.0, 13.0),
                    );
                    ui.painter().rect_filled(bar, 1.0, white);
                }
            } else {
                let tri =
                    [(-4.0, -7.0), (7.0, 0.0), (-4.0, 7.0)].map(|(x, y)| c + egui::vec2(x, y));
                let shape = egui::Shape::convex_polygon(tri.to_vec(), white, egui::Stroke::NONE);
                ui.painter().add(shape);
            }
            if r.on_hover_text(tip).clicked() {
                self.toggle();
            }
            let end = self.info.duration_secs;
            // While the handle is dragged it keeps its own position; playback seeks on release.
            let id = ui.scope_id().with("seek-drag");
            let mut t = ui.data(|d| d.get_temp::<f64>(id)).unwrap_or(pos);
            let time = format!("{} / {}", clock_text(t), clock_text(end));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(time).monospace());
                ui.spacing_mut().slider_width = ui.available_width() - 8.0;
                let bar = egui::Slider::new(&mut t, 0.0..=end.max(0.001)).show_value(false);
                let r = ui.add_enabled(end > 0.0, bar).on_hover_text("Seek");
                if r.dragged() {
                    ui.data_mut(|d| d.insert_temp(id, t));
                } else if r.drag_stopped() || r.changed() {
                    ui.data_mut(|d| d.remove::<f64>(id));
                    self.seek(t);
                }
            });
        });
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stream = None; // stops the sound first
        self.tx = channel().0; // drops the decoder's channel: its thread ends
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// "m:ss", or "h:mm:ss" from one hour.
fn clock_text(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Label of a band under its slider: 31, 62, …, 1k, …, 16k.
fn band_label(hz: u32) -> String {
    if hz >= 1000 {
        format!("{}k", hz / 1000)
    } else {
        hz.to_string()
    }
}

/// Ten vertical band sliders and a volume slider (±12 dB), presets, Reset, and the hints of
/// the item's target format. True when the playback should take the new levels: a slider
/// was released (not while it is dragged), moved by keyboard, or a preset / Reset was picked.
fn eq_ui(ui: &mut egui::Ui, eq: &mut Equalizer, slider_h: f32, target: OutputFormat) -> bool {
    let mut apply = false;
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Equalizer").small().strong().weak());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_enabled(!eq.is_flat(), egui::Button::new("Reset"))
                .on_hover_text("Flat equalizer, volume 0 dB")
                .clicked()
            {
                *eq = Equalizer::default();
                apply = true;
            }
            let presets = Equalizer::presets();
            let current = presets
                .iter()
                .find(|(_, p)| p.gains_db == eq.gains_db)
                .map_or("Custom", |(n, _)| *n);
            egui::ComboBox::from_id_salt("eq-preset")
                .width(150.0)
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for (name, p) in presets {
                        if ui.selectable_label(current == *name, *name).clicked() {
                            eq.gains_db = p.gains_db; // the volume stays as set
                            apply = true;
                        }
                    }
                })
                .response
                .on_hover_text("Presets");
        });
    });
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.spacing_mut().slider_width = slider_h;
        ui.spacing_mut().interact_size.y = 26.0;
        let column = |ui: &mut egui::Ui, v: &mut f32, label: &str, tip: &str| {
            ui.allocate_ui_with_layout(
                egui::vec2(26.0, slider_h + 20.0),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let s = egui::Slider::new(v, -EQ_MAX_DB..=EQ_MAX_DB)
                        .vertical()
                        .show_value(false)
                        .step_by(0.5);
                    let r = ui.add(s);
                    let mut done = r.drag_stopped() || (r.changed() && !r.dragged());
                    if r.double_clicked() {
                        *v = 0.0; // double-click resets the band (or volume) to 0 dB
                        done = true;
                    }
                    r.on_hover_text(format!("{tip}: {:+.1} dB", *v));
                    ui.label(egui::RichText::new(label).small());
                    done
                },
            )
            .inner
        };
        for (g, hz) in eq.gains_db.iter_mut().zip(EQ_BANDS_HZ) {
            apply |= column(ui, g, &band_label(hz), &format!("{hz} Hz"));
        }
        // A fixed-height line: `separator` would stretch the card to the bottom of the window.
        let (line, _) = ui.allocate_exact_size(egui::vec2(13.0, slider_h), egui::Sense::hover());
        let border = pal(ui.visuals().dark_mode).border_strong;
        ui.painter().vline(
            line.center().x,
            line.y_range(),
            egui::Stroke::new(1.0, border),
        );
        apply |= column(ui, &mut eq.volume_db, "Vol", "Volume");
    });
    ui.add_space(4.0);
    ui.label(egui::RichText::new("Reverb").small().strong().weak());
    ui.horizontal(|ui| {
        ui.spacing_mut().slider_width = 90.0;
        // Same as the bands: applied on release, double-click restores the default.
        let knob =
            |ui: &mut egui::Ui, v: &mut f32, on: bool, label: &str, tip: &str, reset: f32| {
                ui.add_enabled(on, egui::Label::new(egui::RichText::new(label).small()));
                let s = egui::Slider::new(v, 0.0..=100.0)
                    .show_value(false)
                    .step_by(1.0);
                let r = ui.add_enabled(on, s);
                let mut done = r.drag_stopped() || (r.changed() && !r.dragged());
                if r.double_clicked() {
                    *v = reset;
                    done = true;
                }
                r.on_hover_text(format!("{tip}: {:.0} %", *v));
                done
            };
        apply |= knob(
            ui,
            &mut eq.reverb_mix,
            true,
            "Amount",
            "Reverb amount (0 = off)",
            0.0,
        );
        ui.add_space(6.0);
        let on = eq.reverb_mix > 0.0;
        apply |= knob(
            ui,
            &mut eq.reverb_room,
            on,
            "Room",
            "Room size, small to large",
            50.0,
        );
    });
    let hint = match target {
        OutputFormat::Video(VideoFormat::MkvRemux) if !eq.is_flat() => {
            Some("With EQ or reverb, the sound is re-encoded; the video is still copied.")
        }
        OutputFormat::Video(VideoFormat::Gif) => Some("GIF has no sound: EQ and reverb not used."),
        _ => None,
    };
    if let Some(h) = hint {
        ui.label(egui::RichText::new(h).small().weak());
    }
    apply
}

/// Default output device and its preferred configuration.
fn output_device() -> Result<(cpal::Device, cpal::SupportedStreamConfig), String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no audio output device")?;
    let config = device.default_output_config().map_err(|e| e.to_string())?;
    Ok((device, config))
}

fn start_stream(
    device: &cpal::Device,
    config: cpal::SupportedStreamConfig,
    state: Arc<Mutex<State>>,
) -> Result<cpal::Stream, String> {
    let format = config.sample_format();
    let config: cpal::StreamConfig = config.into();
    let stream = match format {
        cpal::SampleFormat::F32 => build::<f32>(device, config, state),
        cpal::SampleFormat::I16 => build::<i16>(device, config, state),
        cpal::SampleFormat::I32 => build::<i32>(device, config, state),
        f => return Err(format!("unsupported sample format {f}")),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn build<T: cpal::SizedSample + cpal::FromSample<f32>>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    state: Arc<Mutex<State>>,
) -> Result<cpal::Stream, cpal::Error> {
    let (channels, rate) = (usize::from(config.channels), f64::from(config.sample_rate));
    let on_error = state.clone();
    device.build_output_stream(
        config,
        move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
            lock(&state).play_into(out, channels, rate);
        },
        move |e: cpal::Error| {
            use cpal::ErrorKind::{DeviceNotAvailable, StreamInvalidated};
            if matches!(e.kind(), DeviceNotAvailable | StreamInvalidated) {
                // The wall clock takes over: the picture keeps playing.
                let mut s = lock(&on_error);
                s.audio_out = false;
                s.device_lost = true;
                s.audio.clear(); // nothing plays it any more: the end must still be reached
                s.played = 0;
            }
        },
        None,
    )
}

/// Decoder thread: keeps each stream decoded `LEAD` seconds ahead of the clock, applies
/// seeks and equalizer changes, and ends when the player drops its channel.
fn decode(mut preview: Preview, state: &Mutex<State>, rx: &Receiver<Cmd>, ctx: &egui::Context) {
    let has_video = preview.info().has_video;
    // Time decoded so far in each stream.
    let (mut audio_at, mut video_at) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    loop {
        let wait = {
            let mut s = lock(state);
            let target = s.clock() + LEAD;
            // The sound counts when it is heard, or when it is all there is (to reach the end).
            let audio = s.audio_out || !has_video;
            let behind = (audio && audio_at < target) || (has_video && video_at < target);
            let lead = match (audio, has_video) {
                (true, true) => audio_at.max(video_at),
                (true, false) => audio_at,
                _ => video_at,
            };
            s.idle = s.eof || !behind || lead > target + MAX_SKEW;
            s.update_clock();
            s.idle
        };
        let cmd = if wait {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return,
            }
        };
        if let Some(first) = cmd {
            // Only the last seek and equalizer of a burst (a dragged slider) matter.
            let (mut seek, mut eq) = (None, None);
            for c in std::iter::once(first).chain(rx.try_iter()) {
                match c {
                    Cmd::Seek(t) => seek = Some(t),
                    Cmd::Eq(e) => eq = Some(e),
                }
            }
            let mut r = eq.map_or(Ok(()), |e| preview.set_equalizer(e));
            let seek = {
                let mut s = lock(state);
                let now = s.clock();
                // Sound decoded far ahead (long chunks) has the old EQ: decode it again.
                let stale = eq.is_some() && s.audio_out && audio_at > now + 2.0 * LEAD;
                let seek = seek.or(stale.then_some(now));
                if let Some(t) = seek {
                    s.reset(t); // drops what was decoded before; only this thread adds to it
                }
                seek
            };
            if let Some(t) = seek {
                (audio_at, video_at) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
                r = r.and_then(|()| preview.seek(t));
            }
            if let Err(e) = r {
                lock(state).error = Some(e.to_string());
            }
            continue;
        }
        if wait {
            continue;
        }
        let next = preview.next();
        let mut s = lock(state);
        match next {
            Ok(Some(Chunk::Video {
                pts_secs,
                width,
                height,
                rgba,
            })) => {
                video_at = video_at.max(pts_secs);
                s.video.push_back(Frame {
                    pts: pts_secs,
                    size: [width as usize, height as usize],
                    rgba,
                });
                // Frames already late, e.g. while the window is minimized and nothing draws.
                let now = s.clock();
                while s.video.len() > 2 && s.video[1].pts <= now {
                    s.video.pop_front();
                }
                ctx.request_repaint();
            }
            Ok(Some(Chunk::Audio { pts_secs, samples })) => {
                audio_at = audio_at.max(pts_secs);
                if s.audio_out {
                    s.audio.push_back((pts_secs, samples));
                }
            }
            Ok(None) => {
                s.eof = true;
                ctx.request_repaint();
            }
            Err(e) => {
                s.eof = true;
                s.error = Some(format!("Preview stopped: {e}"));
                ctx.request_repaint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(clock_text(0.0), "0:00");
        assert_eq!(clock_text(75.9), "1:15");
        assert_eq!(clock_text(3725.0), "1:02:05");
        let labels: Vec<String> = EQ_BANDS_HZ.iter().map(|&hz| band_label(hz)).collect();
        assert_eq!(
            labels,
            ["31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"]
        );
    }

    /// The real decoder thread, a simulated device pulling 10 ms of sound per step and the
    /// UI's frame pick, on a file muxed in long chunks per stream (video 0-1 s, audio 0-2 s,
    /// video 1-2 s, ...): a first picture while paused, then the sound never runs dry, the
    /// clock never goes back, the picture keeps up, and a new EQ is heard within 0.3 s.
    #[test]
    fn chunk_interleaved_file_stays_in_sync() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chunked.mp4");
        let rate = 48_000;
        let preview = Preview::open(&path, rate, 2).unwrap();
        let state = Arc::new(Mutex::new(State {
            audio_out: true,
            show_next: true,
            ..State::default()
        }));
        let (tx, rx) = channel();
        let st = state.clone();
        let ctx = egui::Context::default();
        let decoder = std::thread::spawn(move || decode(preview, &st, &rx, &ctx));
        std::thread::sleep(Duration::from_millis(300));
        let first = lock(&state).video.front().map(|f| f.pts);
        assert!(first.is_some_and(|t| t < 0.05), "first picture: {first:?}");
        lock(&state).set_playing(true);
        let mut out = vec![0.0f32; 960]; // 10 ms of stereo at 48 kHz
        let (mut last, mut shown) = (0.0, 0.0);
        let (mut eq_sent, mut heard) = (None, false);
        for step in 0..200 {
            std::thread::sleep(Duration::from_millis(5));
            let mut s = lock(&state);
            s.play_into(&mut out, 2, f64::from(rate));
            let now = s.clock();
            assert!(now >= last - 1e-6, "clock went back from {last} to {now}");
            assert!(s.since.is_none(), "sound ran dry at {now}");
            last = now;
            while s.video.front().is_some_and(|f| f.pts <= now) {
                shown = s.video.pop_front().map_or(shown, |f| f.pts);
            }
            assert!(
                now - shown < 0.1,
                "picture at {shown} lags the sound at {now}"
            );
            // Past 1.1 s the sound is decoded up to 2 s: a louder EQ must not wait for it.
            if now > 1.1 && eq_sent.is_none() {
                let loud = Equalizer {
                    gains_db: [12.0; 10],
                    ..Equalizer::default()
                };
                tx.send(Cmd::Eq(loud)).unwrap();
                eq_sent = Some(step);
            }
            let peak = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            if let Some(sent) = eq_sent.filter(|_| !heard && peak > 0.3) {
                assert!(step - sent <= 30, "EQ heard {} steps late", step - sent);
                heard = true;
            }
        }
        assert!(last > 1.5, "the sound drives the clock: reached {last}");
        assert!(heard, "the louder EQ was never heard");
        drop(tx);
        decoder.join().unwrap();
    }

    /// Plays `s` through callbacks of `frames` stereo frames until nothing is left.
    fn play_all(s: &mut State, frames: usize, rate: f64) -> Vec<f32> {
        let (mut played, mut last) = (Vec::new(), s.clock());
        while !s.audio.is_empty() {
            let mut out = vec![9.0f32; frames * 2];
            s.play_into(&mut out, 2, rate);
            assert!(
                s.clock() >= last,
                "clock went back from {last} to {}",
                s.clock()
            );
            last = s.clock();
            played.extend(out);
        }
        played
    }

    #[test]
    fn chunk_times_rounded_to_the_millisecond_lose_no_sample() {
        let rate = 48_000.0;
        let mut s = State {
            audio_out: true,
            ..State::default()
        };
        // 1024 frames each. The 2nd starts exactly where the 1st ends, but `pts + frames / rate`
        // may differ from it by a rounding step; the 3rd starts 1 ms before the 2nd ends, as
        // with a 1 ms time base (MKV, WebM).
        s.audio.push_back((3072.0 / rate, vec![0.25; 2048]));
        s.audio.push_back((4096.0 / rate, vec![0.5; 2048]));
        s.audio.push_back((5120.0 / rate - 0.001, vec![0.75; 2048]));
        s.set_playing(true);
        let played = play_all(&mut s, 7, rate);
        let sound: Vec<f32> = played.into_iter().filter(|&v| v != 0.0).collect();
        assert_eq!(sound.len(), 3 * 2048, "every sample plays");
        assert!(sound[..2048].iter().all(|&v| v == 0.25));
        assert!(sound[2048..4096].iter().all(|&v| v == 0.5));
        assert!(sound[4096..].iter().all(|&v| v == 0.75));
    }

    #[test]
    fn really_late_sound_is_skipped_without_moving_the_clock_back() {
        let rate = 1000.0;
        let mut s = State {
            audio_out: true,
            ..State::default()
        };
        s.reset(1.0); // e.g. a seek to 1 s
        s.audio.push_back((0.5, vec![0.1; 200])); // 0.5-0.6 s: all late, dropped
        s.audio.push_back((0.75, vec![0.2; 600])); // 0.75-1.05 s: its first 250 ms skipped
        s.audio.push_back((1.05, vec![0.3; 20]));
        s.set_playing(true);
        let played = play_all(&mut s, 5, rate);
        let sound: Vec<f32> = played.into_iter().filter(|&v| v != 0.0).collect();
        assert_eq!(sound.len(), 100 + 20);
        assert!(sound[..100].iter().all(|&v| v == 0.2));
        assert!((s.clock() - 1.06).abs() < 1e-9);
    }

    #[test]
    fn audio_drives_the_clock_then_the_wall_clock_takes_over() {
        let mut s = State {
            audio_out: true,
            ..State::default()
        };
        s.audio.push_back((1.0, vec![0.5; 8])); // 4 stereo frames at 4 Hz: 1.0 s
        s.set_playing(true);
        let mut out = [0.0f32; 4];
        s.play_into(&mut out, 2, 4.0);
        assert_eq!(out, [0.5; 4]);
        assert!((s.clock() - 1.5).abs() < 1e-9 && s.since.is_none());
        let mut out = [1.0f32; 8];
        s.play_into(&mut out, 2, 4.0);
        assert_eq!(out, [0.5, 0.5, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0]); // then silence
        assert!((s.clock() - 2.0).abs() < 1e-9);
        // Out of sound at the end of the file: the wall clock runs on from there.
        s.idle = true;
        s.eof = true;
        s.update_clock();
        assert!(s.since.is_some() && s.ended() && s.clock() >= 2.0);
        s.set_playing(false);
        assert!(s.since.is_none());
        let mut out = [1.0f32; 2];
        s.reset(0.0);
        s.audio.push_back((0.0, vec![0.5; 2]));
        s.play_into(&mut out, 2, 4.0); // paused: silence, nothing consumed
        assert_eq!(out, [0.0, 0.0]);
        assert_eq!(s.audio.len(), 1);
    }
}
