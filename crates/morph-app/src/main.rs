//! Morph-Format desktop application.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(feature = "video")]
mod player;
mod queue;

use morph_core::video::{audio_available, h264_available};
#[cfg(debug_assertions)]
use morph_core::VideoFormat;
use morph_core::{AudioFormat, ImageFormat, InputKind, Metadata, OutputFormat};
use queue::{
    choices, format_label, ignores_quality, ignores_resolution, kind_label, run_summary, Item,
    Queue, Settings, Status,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

const ROW_H: f32 = 52.0;
/// Size of the bottom bar's buttons (Convert, Cancel, Open output folder).
const BIG: egui::Vec2 = egui::vec2(170.0, 40.0);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x1F, 0x6F, 0xEB);

fn main() -> eframe::Result {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("embedded icon.png is valid");
    #[allow(unused_mut)] // changed only by the debug hook
    let mut viewport = egui::ViewportBuilder::default()
        .with_icon(icon)
        .with_inner_size([1080.0, 720.0])
        .with_min_inner_size([820.0, 520.0]);
    // Debug hook (see `App::dev_setup`): off-screen and unfocused, to be captured with
    // PrintWindow while someone else uses the desktop. `MORPH_DEV_SIZE=820x520` sets the size.
    #[cfg(debug_assertions)]
    if std::env::var_os("MORPH_DEV_OPEN").is_some() {
        viewport = viewport.with_active(false).with_position([-4000.0, 40.0]);
        let size = std::env::var("MORPH_DEV_SIZE").unwrap_or_default();
        if let Some((w, h)) = size.split_once('x') {
            if let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>()) {
                viewport = viewport.with_inner_size([w, h]);
            }
        }
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Morph-Format",
        options,
        Box::new(|cc| {
            apply_style(&cc.egui_ctx);
            #[allow(unused_mut)]
            let mut app = App::default();
            #[cfg(debug_assertions)]
            app.dev_setup(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

/// Message from the conversion thread to the UI.
enum Event {
    Progress(u64, f32),
    Finished(u64, Status),
    AllDone,
}

/// A batch running on a background thread.
struct Run {
    ids: Vec<u64>,
    rx: Receiver<Event>,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct App {
    queue: Queue,
    settings: Settings,
    run: Option<Run>,
    notice: String,
    /// Preview of the video or audio file clicked in the list.
    #[cfg(feature = "video")]
    player: Option<player::Player>,
    /// The preview shows only its title and play bar.
    #[cfg(feature = "video")]
    player_folded: bool,
}

impl App {
    fn add(&mut self, paths: Vec<PathBuf>) {
        let r = self.queue.add_paths(paths);
        self.notice = match (r.added, r.skipped) {
            (0, 0) => "No files added".into(),
            (a, 0) => format!("{a} added"),
            (a, s) => format!("{a} added · {s} skipped (unsupported format)"),
        };
    }

    /// Debug builds only, for screenshots and checks without driving the mouse:
    /// `MORPH_DEV_OPEN=a;b` adds files, `MORPH_DEV_THEME=light|dark`, `MORPH_DEV_VIDEO=mkv|gif`
    /// sets the video target, `MORPH_DEV_PRESET=<name>` gives every file that EQ preset,
    /// `MORPH_DEV_PREVIEW=<n>` previews the n-th file (`MORPH_DEV_PLAY=1` plays it,
    /// `MORPH_DEV_FOLD=1` folds the panel), `MORPH_DEV_CONVERT=1` converts the queue.
    #[cfg(debug_assertions)]
    fn dev_setup(&mut self, ctx: &egui::Context) {
        let var = |k: &str| std::env::var(k).unwrap_or_default();
        let open = var("MORPH_DEV_OPEN");
        if open.is_empty() {
            return;
        }
        self.add(open.split(';').map(PathBuf::from).collect());
        match var("MORPH_DEV_THEME").as_str() {
            "light" => ctx.set_theme(egui::Theme::Light),
            "dark" => ctx.set_theme(egui::Theme::Dark),
            _ => {}
        }
        match var("MORPH_DEV_VIDEO").as_str() {
            "mkv" => self.settings.video_format = OutputFormat::Video(VideoFormat::MkvRemux),
            "gif" => self.settings.video_format = OutputFormat::Video(VideoFormat::Gif),
            _ => {}
        }
        let preset = var("MORPH_DEV_PRESET");
        if let Some((_, eq)) = morph_core::Equalizer::presets()
            .iter()
            .find(|(n, _)| *n == preset)
        {
            for item in &mut self.queue.items {
                item.eq = *eq;
            }
        }
        #[cfg(feature = "video")]
        if let Some(item) = var("MORPH_DEV_PREVIEW")
            .parse::<usize>()
            .ok()
            .and_then(|n| self.queue.items.get(n))
        {
            self.open_player(item.id, ctx);
            self.player_folded = var("MORPH_DEV_FOLD") == "1";
            if let Some(p) = self
                .player
                .as_ref()
                .filter(|_| var("MORPH_DEV_PLAY") == "1")
            {
                p.toggle();
            }
        }
        if var("MORPH_DEV_CONVERT") == "1" {
            self.start(ctx);
        }
    }

    fn add_files_dialog(&mut self) {
        let picked = rfd::FileDialog::new().pick_files().unwrap_or_default();
        self.add(picked);
    }

    fn add_folder_dialog(&mut self) {
        let picked = rfd::FileDialog::new().pick_folder();
        self.add(picked.into_iter().collect());
    }

    fn start(&mut self, ctx: &egui::Context) {
        let ids = self.queue.runnable();
        if ids.is_empty() {
            return;
        }
        let jobs: Vec<Item> = self
            .queue
            .items
            .iter()
            .filter(|i| ids.contains(&i.id))
            .cloned()
            .collect();
        #[cfg(feature = "video")]
        if self.player.as_ref().is_some_and(|p| ids.contains(&p.id)) {
            self.player = None; // its file is about to be converted
        }
        for &id in &ids {
            self.queue.set_status(id, Status::Pending);
        }
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (settings, ctx, flag) = (self.settings.clone(), ctx.clone(), cancel.clone());
        std::thread::spawn(move || {
            for item in jobs {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let id = item.id;
                // Built right before converting so two outputs never collide.
                let job = settings.job(&item);
                let output = job.output.clone();
                let (ptx, pctx) = (tx.clone(), ctx.clone());
                let progress = move |p: f32| {
                    let _ = ptx.send(Event::Progress(id, p));
                    pctx.request_repaint();
                };
                progress(0.0);
                let status = match morph_core::convert(&job, &progress, &flag) {
                    Ok(()) => Status::Done(output),
                    Err(morph_core::Error::Cancelled) => Status::Pending,
                    Err(e) => Status::Failed(e.to_string()),
                };
                let _ = tx.send(Event::Finished(id, status));
                ctx.request_repaint();
            }
            let _ = tx.send(Event::AllDone);
            ctx.request_repaint();
        });
        self.run = Some(Run { ids, rx, cancel });
    }

    fn poll(&mut self) {
        let Some(run) = &self.run else { return };
        let mut done = false;
        while let Ok(ev) = run.rx.try_recv() {
            match ev {
                Event::Progress(id, p) => self.queue.set_status(id, Status::Running(p)),
                Event::Finished(id, s) => self.queue.set_status(id, s),
                Event::AllDone => done = true,
            }
        }
        if !done {
            return;
        }
        if let Some(run) = self.run.take() {
            let (mut ok, mut failed) = (0, 0);
            for i in self.queue.items.iter().filter(|i| run.ids.contains(&i.id)) {
                match i.status {
                    Status::Done(_) => ok += 1,
                    Status::Failed(_) => failed += 1,
                    _ => {}
                }
            }
            self.notice = run_summary(ok, failed, run.cancel.load(Ordering::Relaxed));
        }
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        ui.heading("Convert to");
        ui.add_space(8.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            // Leave room for the value box ("100 %") and the card margins.
            ui.spacing_mut().slider_width = (ui.available_width() - 84.0).max(80.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            let mut shown = Vec::new();
            let q = &self.queue;
            let empty = q.items.is_empty();
            let video_build = cfg!(feature = "video");
            let image = InputKind::Image(ImageFormat::Png);
            for kind in [image, InputKind::Video, InputKind::Audio] {
                let n = q.count_kind(kind);
                // Empty queue: every task this build can do; otherwise only the queue's kinds.
                if (kind != image && !video_build) || (n == 0 && !empty) {
                    continue;
                }
                let (name, sel) = match kind {
                    InputKind::Video => ("Videos", &mut s.video_format),
                    InputKind::Audio => ("Audio", &mut s.audio_format),
                    InputKind::Image(_) => ("Images", &mut s.image_format),
                };
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        kind_badge(ui, kind, 28.0);
                        ui.label(egui::RichText::new(name).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if kind == InputKind::Audio {
                                help(
                                    ui,
                                    "M4A (AAC), Opus and MP3 are compressed: the bitrate \
                                     follows the source file, up to 320 kbit/s (256 kbit/s \
                                     for Opus).\nWAV is uncompressed and FLAC is lossless: \
                                     no quality is lost, but the files are larger.",
                                );
                            }
                            if n > 0 {
                                let files = if n == 1 {
                                    "1 file".into()
                                } else {
                                    format!("{n} files")
                                };
                                ui.label(egui::RichText::new(files).small().weak());
                            }
                        });
                    });
                    let all = choices(kind);
                    if kind == InputKind::Video {
                        // Video -> video or video -> audio: derived from the target, not stored.
                        let audio_now = matches!(*sel, OutputFormat::Audio(_));
                        let picked = segmented(
                            ui,
                            &[
                                ("🎞 Video", "Convert to another video format"),
                                ("🎵 Audio only", "Keep only the sound track"),
                            ],
                            audio_now as usize,
                        );
                        if let Some(to_audio) = picked.map(|i| i == 1) {
                            if to_audio != audio_now {
                                let first = all
                                    .iter()
                                    .find(|f| matches!(f, OutputFormat::Audio(_)) == to_audio);
                                if let Some(f) = first {
                                    *sel = *f;
                                }
                            }
                        }
                    }
                    let audio_only =
                        kind == InputKind::Video && matches!(*sel, OutputFormat::Audio(_));
                    let opts: Vec<OutputFormat> = all
                        .into_iter()
                        .filter(|f| {
                            kind != InputKind::Video
                                || matches!(f, OutputFormat::Audio(_)) == audio_only
                        })
                        .collect();
                    if !opts.contains(sel) {
                        if let Some(f) = opts.first() {
                            *sel = *f; // e.g. MP4 default hidden when no H.264 encoder
                        }
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                        for f in opts {
                            let chip = egui::Button::selectable(*sel == f, format_label(f))
                                .frame_when_inactive(true)
                                .min_size(egui::vec2(52.0, 30.0));
                            if ui.add(chip).clicked() {
                                *sel = f;
                            }
                        }
                    });
                    let hint = |ui: &mut egui::Ui, t: &str| {
                        ui.label(egui::RichText::new(t).small().weak());
                    };
                    if kind == InputKind::Video && !audio_only {
                        hint(ui, "MKV keeps the original quality and is the fastest.");
                        if !h264_available() {
                            hint(ui, "MP4 unavailable: no H.264 encoder on this system");
                        }
                    }
                    if audio_only {
                        hint(ui, "Keeps only the sound track.");
                    }
                    if (audio_only || kind == InputKind::Audio)
                        && !audio_available(AudioFormat::Mp3)
                    {
                        hint(ui, "MP3 unavailable: no MP3 encoder in this build");
                    }
                });
                shown.push(*sel);
            }
            if empty && video_build {
                ui.label(
                    egui::RichText::new("Once you add files, only the matching cards stay.")
                        .small()
                        .weak(),
                );
            }

            ui.add_space(8.0);
            ui.heading("Options");
            card(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                section(ui, "Quality", false);
                let unused: Vec<&str> = shown
                    .iter()
                    .filter(|f| ignores_quality(**f))
                    .map(|f| format_label(*f))
                    .collect();
                let unused_all = !shown.is_empty() && unused.len() == shown.len();
                ui.add_enabled(!unused_all, egui::Slider::new(&mut s.quality, 1..=100))
                    .on_disabled_hover_text(format!("Not used for {}", unused.join(" / ")));

                ui.add_space(8.0);
                section(ui, "Resolution", false);
                let no_size = !shown.is_empty() && shown.iter().all(|f| ignores_resolution(*f));
                ui.add_enabled_ui(!no_size, |ui| {
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("resolution")
                            .width(ui.available_width() - 36.0)
                            .selected_text(resolution_label(s.resolution))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut s.resolution,
                                    None,
                                    resolution_label(None),
                                );
                                for r in RESOLUTIONS {
                                    ui.selectable_value(
                                        &mut s.resolution,
                                        Some(r),
                                        resolution_label(Some(r)),
                                    );
                                }
                            });
                        help(
                            ui,
                            "Keep original: the size does not change.\n\
                             Otherwise the size is set by the shorter side, like video \
                             quality on YouTube.\n\
                             720p: a 1920 × 1080 video becomes 1280 × 720; \
                             a vertical phone video becomes 720 × 1280.\n\
                             Files already smaller are left as they are.",
                        );
                    })
                })
                .response
                .on_disabled_hover_text("Not used for audio or MKV (no re-encoding)");

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    section(ui, "Metadata", false);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        help(
                            ui,
                            "Hidden information stored inside photos (EXIF): date taken, \
                             camera and settings, and often the GPS location where it was \
                             taken.\nStrip: removes it, safer before sharing.\n\
                             Keep: copies it to the converted file.\n\
                             Videos and audio follow the same choice (location, tags).",
                        );
                    });
                });
                let keep = (s.metadata == Metadata::Keep) as usize;
                let picked = segmented(
                    ui,
                    &[
                        ("Strip", "Removes EXIF, GPS location, camera info"),
                        ("Keep", "Copies it to the converted file"),
                    ],
                    keep,
                );
                if let Some(i) = picked {
                    s.metadata = [Metadata::Strip, Metadata::Keep][i];
                }

                ui.add_space(8.0);
                section(ui, "Output folder", false);
                let folder = s
                    .out_dir
                    .as_ref()
                    .map_or("Next to the originals".to_string(), |p| {
                        p.display().to_string()
                    });
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Choose…").clicked() {
                            s.out_dir = rfd::FileDialog::new().pick_folder().or(s.out_dir.take());
                        }
                        if s.out_dir.is_some()
                            && ui
                                .button("Reset")
                                .on_hover_text("Save next to the original files")
                                .clicked()
                        {
                            s.out_dir = None;
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.label("📁");
                            ui.add(egui::Label::new(folder.as_str()).truncate())
                                .on_hover_text(folder.as_str());
                        });
                    });
                });
            });
        });
    }

    fn drop_zone(&mut self, ui: &mut egui::Ui) {
        let p = pal(ui.visuals().dark_mode);
        let video = cfg!(feature = "video");
        let mut formats = String::from("Images: PNG, JPEG, WebP, GIF, BMP");
        if cfg!(feature = "heic") {
            formats.push_str(", HEIC");
        }
        if video {
            formats.push_str("\nVideos: MP4, MOV, MKV, WebM, AVI");
            formats.push_str("\nAudio: MP3, WAV, FLAC, OGG, Opus, M4A, AAC");
        }
        // Dashed rounded outline around the whole central area: the drop target.
        let zone = ui.available_rect_before_wrap();
        let mut outline = Vec::new();
        egui::epaint::tessellator::path::rounded_rectangle(
            &mut outline,
            egui::epaint::RoundedRect::new(zone.shrink(1.0), 14.0),
        );
        outline.push(outline[0]);
        ui.painter().rect_filled(zone, 14.0, p.card);
        ui.painter().extend(egui::Shape::dashed_line(
            &outline,
            egui::Stroke::new(1.5, p.border_strong),
            8.0,
            6.0,
        ));
        ui.add_space((zone.height() / 2.0 - if video { 170.0 } else { 140.0 }).max(16.0));
        ui.vertical_centered(|ui| {
            ui.horizontal(|ui| {
                let kinds: &[InputKind] = if video {
                    &[
                        InputKind::Image(ImageFormat::Png),
                        InputKind::Video,
                        InputKind::Audio,
                    ]
                } else {
                    &[InputKind::Image(ImageFormat::Png)]
                };
                let w = kinds.len() as f32 * 56.0 - 12.0;
                ui.add_space((ui.available_width() - w) / 2.0);
                ui.spacing_mut().item_spacing.x = 12.0;
                for &k in kinds {
                    kind_badge(ui, k, 44.0);
                }
            });
            ui.add_space(12.0);
            let what = if video {
                "Drop photos, videos, audio or folders here"
            } else {
                "Drop images or folders here"
            };
            ui.label(egui::RichText::new(what).size(20.0).strong());
            ui.add_space(2.0);
            ui.label(egui::RichText::new("or pick them from your computer").weak());
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let w = 2.0 * 140.0 + 8.0;
                ui.add_space((ui.available_width() - w) / 2.0);
                let add = primary_button("+  Add files…", egui::vec2(140.0, 36.0));
                if ui.add(add).on_hover_text("Add files (Ctrl+O)").clicked() {
                    self.add_files_dialog();
                }
                let folder = egui::Button::new("📁  Add folder…").min_size(egui::vec2(140.0, 36.0));
                if ui.add(folder).clicked() {
                    self.add_folder_dialog();
                }
            });
            ui.add_space(18.0);
            ui.label(egui::RichText::new(formats).small().weak());
        });
    }

    fn queue_ui(&mut self, ui: &mut egui::Ui) {
        if self.queue.items.is_empty() {
            self.drop_zone(ui);
            return;
        }
        let running = self.run.is_some();
        let rtl = egui::Layout::right_to_left(egui::Align::Center);
        let ltr = egui::Layout::left_to_right(egui::Align::Center);
        ui.horizontal(|ui| {
            ui.heading("Files");
            let n = self.queue.items.len();
            ui.label(egui::RichText::new(n.to_string()).weak());
            ui.with_layout(rtl, |ui| {
                if ui
                    .add_enabled(!running, egui::Button::new("📁  Add folder…"))
                    .clicked()
                {
                    self.add_folder_dialog();
                }
                if ui
                    .add_enabled(!running, egui::Button::new("+  Add files…"))
                    .on_hover_text("Add files (Ctrl+O)")
                    .clicked()
                {
                    self.add_files_dialog();
                }
                let clear = egui::Button::new("Clear finished").frame(false);
                if ui
                    .add_enabled(!running && self.queue.has_finished(), clear)
                    .on_hover_text("Remove converted and failed files from the list")
                    .clicked()
                {
                    self.queue.clear_finished();
                }
            });
        });
        ui.add_space(6.0);
        #[cfg(feature = "video")]
        {
            self.player_ui(ui);
            ui.add_space(6.0);
        }

        let settings = &self.settings;
        let mut remove = None;
        let mut clicked = None;
        let p = pal(ui.visuals().dark_mode);
        let selected = self.preview_id();
        let in_run = |id: u64| self.run.as_ref().is_some_and(|r| r.ids.contains(&id));
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            for item in &self.queue.items {
                // Video and audio rows open the preview (not while being converted).
                let previewable = cfg!(feature = "video")
                    && matches!(item.kind, InputKind::Video | InputKind::Audio)
                    && !in_run(item.id);
                let sense = if previewable {
                    egui::Sense::click()
                } else {
                    egui::Sense::hover()
                };
                let row = ui.scope_builder(egui::UiBuilder::new().sense(sense), |ui| {
                    // Selectable labels would take the click: the whole row opens the preview.
                    ui.style_mut().interaction.selectable_labels = false;
                    let r = ui.response();
                    let stroke = if selected == Some(item.id) {
                        egui::Stroke::new(2.0, ACCENT)
                    } else if previewable && r.has_focus() {
                        egui::Stroke::new(1.5, p.text) // keyboard focus
                    } else if previewable && r.hovered() {
                        egui::Stroke::new(1.0, p.border_strong)
                    } else {
                        egui::Stroke::new(1.0, p.border)
                    };
                    egui::Frame::new()
                        .fill(p.card)
                        .stroke(stroke)
                        .corner_radius(10)
                        .inner_margin(egui::Margin::symmetric(10, 0))
                        .show(ui, |ui| {
                            let size = egui::vec2(ui.available_width(), ROW_H);
                            ui.allocate_ui_with_layout(size, rtl, |ui| {
                                let rm = egui::Button::new(egui::RichText::new("✕").weak())
                                    .frame(false)
                                    .min_size(egui::vec2(28.0, 28.0));
                                if ui
                                    .add_enabled(!running, rm)
                                    .on_hover_text("Remove from the list")
                                    .on_disabled_hover_text("Remove from the list")
                                    .clicked()
                                {
                                    remove = Some(item.id);
                                }
                                ui.allocate_ui_with_layout(egui::vec2(150.0, ROW_H), rtl, |ui| {
                                    status_ui(ui, &item.status, p.success, p.error)
                                });
                                if !item.eq.is_flat() {
                                    eq_badge(ui, p.link);
                                }
                                ui.with_layout(ltr, |ui| {
                                    kind_badge(ui, item.kind, 32.0);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.add_space(8.0); // centres the two lines in the row
                                        let name = item
                                            .path
                                            .file_name()
                                            .unwrap_or_default()
                                            .to_string_lossy();
                                        ui.add(egui::Label::new(name).truncate());
                                        let sub = match &item.status {
                                            Status::Done(out) => egui::RichText::new(format!(
                                                "Saved as {}",
                                                out.file_name()
                                                    .unwrap_or_default()
                                                    .to_string_lossy()
                                            ))
                                            .weak(),
                                            Status::Failed(msg) => {
                                                egui::RichText::new(msg).color(p.error)
                                            }
                                            _ => egui::RichText::new(format!(
                                                "{} → {}",
                                                kind_label(item.kind),
                                                format_label(settings.target(item.kind))
                                            ))
                                            .weak(),
                                        };
                                        let r = ui.add(egui::Label::new(sub.small()).truncate());
                                        match &item.status {
                                            Status::Done(out) => {
                                                r.on_hover_text(out.display().to_string());
                                            }
                                            Status::Failed(msg) => {
                                                r.on_hover_text(msg);
                                            }
                                            _ => {}
                                        }
                                    });
                                });
                            });
                        });
                });
                let tip = "Preview and equalizer";
                if previewable && row.response.on_hover_text(tip).clicked() {
                    clicked = Some(item.id);
                }
            }
        });
        if let Some(id) = remove {
            self.queue.remove(id);
        }
        #[cfg(feature = "video")]
        if let Some(id) = clicked.filter(|&id| selected != Some(id)) {
            self.open_player(id, ui.ctx());
        }
        #[cfg(not(feature = "video"))]
        let _ = clicked;
    }

    /// Queue id of the file shown in the preview panel.
    #[cfg(feature = "video")]
    fn preview_id(&self) -> Option<u64> {
        self.player.as_ref().map(|p| p.id)
    }

    #[cfg(not(feature = "video"))]
    fn preview_id(&self) -> Option<u64> {
        None
    }

    #[cfg(feature = "video")]
    fn open_player(&mut self, id: u64, ctx: &egui::Context) {
        self.player = None; // stops the previous file first
        let Some(item) = self.queue.items.iter().find(|i| i.id == id) else {
            return;
        };
        match player::Player::open(ctx, id, &item.path, item.eq) {
            Ok(p) => self.player = Some(p),
            Err(e) => {
                let name = item.path.file_name().unwrap_or_default().to_string_lossy();
                self.notice = format!("Can't preview {name}: {e}");
            }
        }
    }

    /// Stops the player whose file left the list (removed, cleared, even the last one).
    #[cfg(feature = "video")]
    fn drop_gone_player(&mut self) {
        if let Some(id) = self.preview_id() {
            if !self.queue.items.iter().any(|i| i.id == id) {
                self.player = None;
            }
        }
    }

    /// The preview panel above the list.
    #[cfg(feature = "video")]
    fn player_ui(&mut self, ui: &mut egui::Ui) {
        let Some(player) = &mut self.player else {
            return;
        };
        let Some(item) = self.queue.items.iter_mut().find(|i| i.id == player.id) else {
            return;
        };
        let target = self.settings.target(item.kind);
        if player.ui(ui, item, target, &mut self.player_folded) {
            self.player = None;
        }
    }

    fn bottom_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if let Some(run) = &self.run {
            let progress: f32 = self
                .queue
                .items
                .iter()
                .filter(|i| run.ids.contains(&i.id))
                .map(|i| match i.status {
                    Status::Done(_) | Status::Failed(_) => 1.0,
                    Status::Running(p) => p,
                    Status::Pending => 0.0,
                })
                .sum();
            let total = run.ids.len().max(1);
            let current = (progress.floor() as usize + 1).min(total);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.visuals_mut().extreme_bg_color = pal(ui.visuals().dark_mode).border;
                let cancel = egui::Button::new("Cancel").min_size(BIG);
                if ui.add(cancel).on_hover_text("Cancel (Esc)").clicked() {
                    run.cancel.store(true, Ordering::Relaxed);
                }
                ui.add(
                    egui::ProgressBar::new(progress / total as f32)
                        .desired_width(ui.available_width())
                        .desired_height(BIG.y)
                        .corner_radius(8)
                        .text(format!("Converting {current} of {total}…")),
                );
            });
            return;
        }
        ui.horizontal(|ui| {
            egui::widgets::global_theme_preference_buttons(ui);
            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let n = self.queue.runnable().len();
                let text = match n {
                    0 => "Convert".to_string(),
                    1 => "Convert 1 file".to_string(),
                    n => format!("Convert {n} files"),
                };
                let tip = "Convert (Ctrl+Enter)";
                if ui
                    .add_enabled(n > 0, primary_button(&text, BIG))
                    .on_hover_text(tip)
                    .on_disabled_hover_text(tip)
                    .clicked()
                {
                    self.start(ctx);
                }
                if let Some(dir) = self.queue.last_output_dir() {
                    let open = egui::Button::new("📁  Open output folder").min_size(BIG);
                    if ui.add(open).clicked() {
                        open_folder(&dir);
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let text = if self.notice.is_empty() {
                        "Ctrl+O: add files · Ctrl+Enter: convert · Esc: cancel"
                    } else {
                        &self.notice
                    };
                    ui.add(egui::Label::new(egui::RichText::new(text).weak()).truncate());
                });
            });
        });
    }
}

/// Resolution presets: shorter side in pixels.
const RESOLUTIONS: [u32; 6] = [2160, 1440, 1080, 720, 480, 360];

fn resolution_label(r: Option<u32>) -> String {
    match r {
        None => "Keep original".into(),
        Some(2160) => "4K (2160p)".into(),
        Some(r) => format!("{r}p"),
    }
}

/// Small round "?" that explains a setting on hover, and keeps it open on click.
fn help(ui: &mut egui::Ui, text: &str) {
    let r = ui.add(egui::Button::new("?").small().corner_radius(8));
    let open = egui::Popup::from_toggle_button_response(&r)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(260.0)
        .show(|ui| ui.label(text))
        .is_some();
    if !open {
        r.on_hover_text(text);
    }
}

/// Small bold weak label opening a settings group (`gap` adds the space between groups).
fn section(ui: &mut egui::Ui, text: &str, gap: bool) {
    if gap {
        ui.add_space(12.0);
    }
    ui.label(egui::RichText::new(text).small().strong().weak());
}

/// Rounded, bordered box grouping related controls, as wide as the panel.
fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let p = pal(ui.visuals().dark_mode);
    egui::Frame::new()
        .fill(p.card)
        .stroke(egui::Stroke::new(1.0, p.border))
        .corner_radius(10)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

/// Row of equal-width toggle buttons (label, tooltip), one selected; returns the clicked index.
fn segmented(ui: &mut egui::Ui, options: &[(&str, &str)], selected: usize) -> Option<usize> {
    let mut clicked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let gaps = 6.0 * (options.len() - 1) as f32;
        let w = (ui.available_width() - gaps) / options.len() as f32;
        for (i, (label, tip)) in options.iter().enumerate() {
            let b = egui::Button::selectable(i == selected, *label)
                .frame_when_inactive(true)
                .min_size(egui::vec2(w, 30.0));
            if ui.add(b).on_hover_text(*tip).clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

/// Filled accent button for the main action of a screen.
fn primary_button(text: &str, size: egui::Vec2) -> egui::Button<'static> {
    let text = egui::RichText::new(text)
        .strong()
        .color(egui::Color32::WHITE);
    egui::Button::new(text).fill(ACCENT).min_size(size)
}

/// Rounded square with the symbol of an input kind, tinted per kind.
fn kind_badge(ui: &mut egui::Ui, kind: InputKind, size: f32) {
    let p = pal(ui.visuals().dark_mode);
    let (glyph, tint, name) = match kind {
        InputKind::Image(_) => ("🖼", p.image, "Image"),
        InputKind::Video => ("🎞", p.video, "Video"),
        InputKind::Audio => ("🎵", p.audio, "Audio"),
    };
    let (rect, r) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, size * 0.28, tint.gamma_multiply(0.16));
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        glyph,
        egui::FontId::proportional(size * 0.5),
        tint,
    );
    r.on_hover_text(name);
}

/// Small "EQ" chip on rows whose file has its own equalizer.
/// Painted at a fixed size: a frame would take the row's full height.
fn eq_badge(ui: &mut egui::Ui, color: egui::Color32) {
    let font = egui::FontId::proportional(12.0);
    let galley = ui.painter().layout_no_wrap("EQ".into(), font, color);
    let size = galley.size() + egui::vec2(12.0, 4.0);
    let (rect, r) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 6.0, color.gamma_multiply(0.16));
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
    r.on_hover_text("This file has its own equalizer");
}

/// Status cell: symbol + word, so colour is never the only cue.
fn status_ui(ui: &mut egui::Ui, status: &Status, ok: egui::Color32, err: egui::Color32) {
    match status {
        Status::Pending => {
            ui.label(egui::RichText::new("• Waiting").weak());
        }
        Status::Running(p) => {
            // Progress track: the default (white in light mode) vanishes on cards.
            ui.visuals_mut().extreme_bg_color = pal(ui.visuals().dark_mode).border;
            ui.add(
                egui::ProgressBar::new(*p)
                    .desired_width(ui.available_width())
                    .corner_radius(6)
                    .show_percentage(),
            );
        }
        Status::Done(path) => {
            let show = ui
                .button("Show")
                .on_hover_text("Open the folder of the converted file");
            if show.clicked() {
                if let Some(dir) = path.parent() {
                    open_folder(dir);
                }
            }
            ui.label(egui::RichText::new("✓ Done").strong().color(ok))
                .on_hover_text(path.display().to_string());
        }
        Status::Failed(msg) => {
            ui.label(egui::RichText::new("✗ Failed").strong().color(err))
                .on_hover_text(msg);
        }
    }
}

struct Palette {
    central: egui::Color32,
    side: egui::Color32,
    card: egui::Color32,
    stripe: egui::Color32,
    border: egui::Color32,
    /// Drop-zone outline: more visible than card borders.
    border_strong: egui::Color32,
    text: egui::Color32,
    weak: egui::Color32,
    link: egui::Color32,
    success: egui::Color32,
    error: egui::Color32,
    image: egui::Color32,
    video: egui::Color32,
    audio: egui::Color32,
}

fn pal(dark: bool) -> Palette {
    let c = |h: u32| egui::Color32::from_rgb((h >> 16) as u8, (h >> 8) as u8, h as u8);
    if dark {
        Palette {
            central: c(0x16171A),
            side: c(0x1D1F23),
            card: c(0x24272C),
            stripe: c(0x222428),
            border: c(0x33363C),
            border_strong: c(0x4A4F57),
            text: c(0xE6E8EB),
            weak: c(0xA0A6AE),
            link: c(0x6CA6FF),
            success: c(0x3FB950),
            error: c(0xF85149),
            image: c(0x3DD6B5),
            video: c(0xB18CFF),
            audio: c(0xFFAA4D),
        }
    } else {
        Palette {
            central: c(0xF4F5F7),
            side: c(0xFAFBFC),
            card: c(0xFFFFFF),
            stripe: c(0xF2F4F7),
            border: c(0xDDE1E6),
            border_strong: c(0xA9B0BA),
            text: c(0x1F2328),
            weak: c(0x5C6370),
            link: c(0x0B5CD5),
            success: c(0x1A7F37),
            error: c(0xCF222E),
            image: c(0x0B7A63),
            video: c(0x6B3FD0),
            audio: c(0xB25400),
        }
    }
}

fn visuals(dark: bool) -> egui::Visuals {
    let p = pal(dark);
    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.panel_fill = p.central;
    v.window_fill = p.central;
    v.faint_bg_color = p.stripe;
    v.weak_text_color = Some(p.weak);
    v.hyperlink_color = p.link;
    v.error_fg_color = p.error;
    v.selection.bg_fill = ACCENT;
    // Deviation from the report: egui draws selected text with this colour on the accent fill,
    // so white (not accent) keeps it readable.
    v.selection.stroke = egui::Stroke::new(1.5, egui::Color32::WHITE);
    v.window_corner_radius = 8.into();
    v.widgets.noninteractive.bg_stroke.color = p.border;
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.fg_stroke.color = p.text;
        w.corner_radius = 6.into();
    }
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, p.border);
    v
}

/// Applies the type scale, spacing and per-theme colours once at startup.
fn apply_style(ctx: &egui::Context) {
    use egui::{FontFamily::Proportional, FontId, TextStyle};
    ctx.set_visuals_of(egui::Theme::Light, visuals(false));
    ctx.set_visuals_of(egui::Theme::Dark, visuals(true));
    ctx.all_styles_mut(|style| {
        for (ts, size) in [
            (TextStyle::Small, 12.0),
            (TextStyle::Body, 14.0),
            (TextStyle::Button, 14.0),
            (TextStyle::Heading, 18.0),
        ] {
            style
                .text_styles
                .insert(ts, FontId::new(size, Proportional));
        }
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(13.0));
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size.y = 28.0;
        style.spacing.slider_width = 200.0;
        // Show help tooltips quickly, even if the cursor moves slightly.
        style.interaction.tooltip_delay = 0.2;
        style.interaction.show_tooltips_only_when_still = false;
    });
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll();

        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            self.add(dropped);
        }
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let running = self.run.is_some();

        let (open, go, esc) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::COMMAND, egui::Key::O),
                i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
            )
        });
        if let Some(run) = &self.run {
            if esc {
                run.cancel.store(true, Ordering::Relaxed);
            }
        } else {
            if open {
                self.add_files_dialog();
            }
            if go {
                self.start(&ctx);
            }
        }

        let p = pal(ctx.theme() == egui::Theme::Dark);
        let side = p.side;
        // Bottom first so the bar spans the full width.
        egui::Panel::bottom("actions")
            .frame(
                egui::Frame::new()
                    .fill(side)
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| self.bottom_bar(ui, &ctx));

        egui::Panel::right("settings")
            .exact_size(320.0)
            .frame(egui::Frame::new().fill(side).inner_margin(16))
            .show(ui, |ui| {
                ui.add_enabled_ui(!running, |ui| self.settings_ui(ui));
            });

        egui::CentralPanel::no_frame()
            .frame(egui::Frame::new().fill(p.central).inner_margin(16))
            .show(ui, |ui| self.queue_ui(ui));
        #[cfg(feature = "video")]
        self.drop_gone_player();

        if hovering {
            let rect = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("drop"),
            ));
            painter.rect_filled(rect, 0.0, egui::Color32::from_black_alpha(160));
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                if running {
                    "Will be added; convert after this batch"
                } else {
                    "Drop to add to the queue"
                },
                egui::FontId::proportional(28.0),
                egui::Color32::WHITE,
            );
        }
    }
}

/// Opens `dir` in the system file manager.
fn open_folder(dir: &std::path::Path) {
    let opener = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener).arg(dir).spawn();
}

#[cfg(all(test, feature = "video"))]
mod tests {
    use super::*;

    #[test]
    fn removing_the_previewed_file_stops_its_player() {
        let clip =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chunked.mp4");
        let mut app = App::default();
        app.add(vec![clip]);
        let id = app.queue.items[0].id;
        app.open_player(id, &egui::Context::default());
        assert_eq!(app.preview_id(), Some(id), "{}", app.notice);
        app.drop_gone_player();
        assert_eq!(app.preview_id(), Some(id)); // still listed: kept
        app.queue.remove(id); // the list is now empty
        app.drop_gone_player();
        assert!(app.player.is_none());
    }
}
