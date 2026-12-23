//! Native controls and live source/receiver monitoring.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use prism_sdk::CodecKind;

use crate::config::{Resolution, Settings};
use crate::pipeline::{Metrics, Preview, Run};

const BASE: Color32 = Color32::from_rgb(18, 21, 25);
const PANEL: Color32 = Color32::from_rgb(26, 30, 35);
const MONITOR: Color32 = Color32::from_rgb(12, 15, 18);
const EDGE: Color32 = Color32::from_rgb(52, 61, 68);
const TEXT: Color32 = Color32::from_rgb(235, 240, 242);
const MUTED: Color32 = Color32::from_rgb(160, 174, 184);
const ACCENT: Color32 = Color32::from_rgb(113, 208, 181);
const ERROR: Color32 = Color32::from_rgb(242, 151, 141);

#[derive(Default)]
struct Pane {
    texture: Option<egui::TextureHandle>,
    frame: Option<u64>,
}

impl Pane {
    fn upload(&mut self, context: &egui::Context, name: &str, preview: &Preview) {
        let image = egui::ColorImage::from_rgba_unmultiplied(preview.size, &preview.rgba);
        if let Some(texture) = self.texture.as_mut() {
            texture.set(image, egui::TextureOptions::LINEAR);
        } else {
            self.texture = Some(context.load_texture(name, image, egui::TextureOptions::LINEAR));
        }
        self.frame = Some(preview.frame);
    }

    fn show(&self, ui: &mut egui::Ui, label: &str, subtitle: &str, canvas_height: f32) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(label).size(17.0).strong().color(TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(frame) = self.frame {
                    ui.label(
                        RichText::new(format!("#{frame:05}"))
                            .monospace()
                            .color(MUTED),
                    );
                }
            });
        });
        ui.label(RichText::new(subtitle).color(MUTED));
        ui.add_space(6.0);
        let size = egui::vec2(ui.available_width(), canvas_height);
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 5.0, MONITOR);
        if let Some(texture) = &self.texture {
            let original = texture.resolution_vec2();
            let factor = (rect.width() / original.x).min(rect.height() / original.y);
            let image_rect = egui::Rect::from_center_size(rect.center(), original * factor);
            painter.image(
                texture.id(),
                image_rect,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Waiting for frames",
                egui::FontId::proportional(14.0),
                MUTED,
            );
        }
    }
}

struct DemoApp {
    settings: Settings,
    displayed_settings: Settings,
    input_path: String,
    show_debug: bool,
    run: Option<Run>,
    source: Pane,
    received: Pane,
    metrics: Metrics,
    sample_at: Instant,
    sample: (u64, u64),
    receive_fps: f64,
    wire_mbps: f64,
    opened: Instant,
    seconds: u64,
    timed_success: Arc<AtomicBool>,
    screenshot: Option<PathBuf>,
    screenshot_result: Arc<Mutex<Option<Result<(), String>>>>,
}

impl DemoApp {
    fn new(
        mut settings: Settings,
        seconds: u64,
        timed_success: Arc<AtomicBool>,
        screenshot_result: Arc<Mutex<Option<Result<(), String>>>>,
    ) -> Self {
        let now = Instant::now();
        let screenshot = settings.screenshot.take();
        let mut app = Self {
            displayed_settings: settings.clone(),
            input_path: settings.input.clone().unwrap_or_default(),
            show_debug: true,
            settings,
            run: None,
            source: Pane::default(),
            received: Pane::default(),
            metrics: Metrics::default(),
            sample_at: now,
            sample: (0, 0),
            receive_fps: 0.0,
            wire_mbps: 0.0,
            opened: now,
            seconds,
            timed_success,
            screenshot,
            screenshot_result,
        };
        app.start();
        app
    }

    fn start(&mut self) {
        self.settings.input =
            (!self.input_path.trim().is_empty()).then(|| self.input_path.trim().to_owned());
        self.displayed_settings = self.settings.clone();
        self.source = Pane::default();
        self.received = Pane::default();
        self.metrics = Metrics::default();
        self.sample_at = Instant::now();
        self.sample = (0, 0);
        self.receive_fps = 0.0;
        self.wire_mbps = 0.0;
        match Run::start(self.settings.clone()) {
            Ok(run) => self.run = Some(run),
            Err(error) => self.metrics.error = Some(error),
        }
    }

    fn poll(&mut self, context: &egui::Context) {
        if let Some(run) = self.run.as_ref() {
            self.metrics = run.snapshot();
            let (source, received) = run.take_previews();
            if let Some(frame) = source {
                self.source.upload(context, "source-monitor", &frame);
            }
            if let Some(frame) = received {
                self.received.upload(context, "receiver-monitor", &frame);
            }
            let elapsed = self.sample_at.elapsed().as_secs_f64();
            if elapsed >= 0.5 {
                self.receive_fps =
                    ratio(self.metrics.decoded.saturating_sub(self.sample.0), elapsed);
                self.wire_mbps = ratio(
                    self.metrics.wire_bytes.saturating_sub(self.sample.1),
                    elapsed,
                ) * 8.0
                    / 1_000_000.0;
                self.sample = (self.metrics.decoded, self.metrics.wire_bytes);
                self.sample_at = Instant::now();
            }
            if run.finished() {
                self.run = None;
            }
        }
    }

    fn p95(&self) -> Option<f64> {
        let mut samples: Vec<_> = self.metrics.latency.iter().copied().collect();
        if samples.is_empty() {
            return None;
        }
        let index = (samples.len() * 95).div_ceil(100) - 1;
        Some(*samples.select_nth_unstable_by(index, f64::total_cmp).1)
    }

    fn session_state(&self) -> (&'static str, Color32) {
        if self.metrics.error.is_some() {
            ("Error", ERROR)
        } else if let Some(run) = self.run.as_ref() {
            if run.stopping() {
                ("Stopping", MUTED)
            } else if run.paused() {
                ("Paused", MUTED)
            } else if self.metrics.decoded != 0 {
                ("Receiving", ACCENT)
            } else {
                ("Starting", MUTED)
            }
        } else {
            ("Stopped", MUTED)
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        let can_edit = self.run.is_none();
        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(7)
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(can_edit, |ui| {
                        ui.label("Resolution");
                        egui::ComboBox::from_id_salt("resolution")
                            .width(80.0)
                            .selected_text(self.settings.resolution.label())
                            .show_ui(ui, |ui| {
                                for profile in Resolution::ALL {
                                    if ui
                                        .selectable_value(
                                            &mut self.settings.resolution,
                                            profile,
                                            profile.label(),
                                        )
                                        .changed()
                                        && profile != Resolution::FullHd
                                    {
                                        self.settings.software_codec = None;
                                    }
                                }
                            });
                        ui.label("Target FPS");
                        egui::ComboBox::from_id_salt("fps")
                            .width(60.0)
                            .selected_text(self.settings.fps.to_string())
                            .show_ui(ui, |ui| {
                                for fps in [24, 30, 60, 120] {
                                    ui.selectable_value(
                                        &mut self.settings.fps,
                                        fps,
                                        fps.to_string(),
                                    );
                                }
                            });
                        egui::ComboBox::from_id_salt("codec")
                            .width(115.0)
                            .selected_text(self.settings.codec_label())
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.settings.software_codec,
                                    None,
                                    "HEVC 4:2:2",
                                );
                                ui.add_enabled_ui(
                                    self.settings.resolution == Resolution::FullHd,
                                    |ui| {
                                        for (codec, name) in [
                                            (CodecKind::Lossless, "Lossless"),
                                            (CodecKind::Radix10, "Radix-10"),
                                            (CodecKind::SplitBlocks, "Split Blocks"),
                                            (CodecKind::Raw, "Raw"),
                                        ] {
                                            ui.selectable_value(
                                                &mut self.settings.software_codec,
                                                Some(codec),
                                                name,
                                            );
                                        }
                                    },
                                );
                            });
                        ui.add_enabled_ui(self.settings.software_codec.is_none(), |ui| {
                            ui.checkbox(&mut self.settings.adaptive, "Adaptive");
                        });
                        let mut loss = self.settings.drop_rate * 100.0;
                        ui.label("Packet drop");
                        if ui
                            .add(
                                egui::DragValue::new(&mut loss)
                                    .range(0.0..=100.0)
                                    .speed(0.1)
                                    .suffix("%"),
                            )
                            .changed()
                        {
                            self.settings.drop_rate = loss / 100.0;
                        }
                    });
                    ui.separator();
                    if let Some(run) = &self.run {
                        if ui
                            .add_enabled(
                                !run.stopping(),
                                egui::Button::new(if run.paused() { "Resume" } else { "Pause" }),
                            )
                            .clicked()
                        {
                            run.toggle_pause();
                        }
                        if ui
                            .add_enabled(!run.stopping(), egui::Button::new("Stop"))
                            .clicked()
                        {
                            run.stop();
                        }
                    } else if ui
                        .add(
                            egui::Button::new(RichText::new("Start test").strong().color(BASE))
                                .fill(ACCENT),
                        )
                        .clicked()
                    {
                        self.start();
                    }
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Source file").color(MUTED));
                    if can_edit {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.input_path)
                                .hint_text("Leave empty for the moving test pattern")
                                .desired_width(ui.available_width().min(620.0)),
                        );
                    } else {
                        ui.label(
                            source_name(self.displayed_settings.input.as_deref())
                                .unwrap_or("Moving test pattern"),
                        );
                    }
                });
            });
    }

    fn details(&self, ui: &mut egui::Ui) {
        let m = &self.metrics;
        let latency = self
            .p95()
            .map_or_else(|| "—".into(), |p| format!("{p:.1} ms"));
        let rate = m.rate.map_or_else(|| "—".into(), |r| format!("{r} Mb/s"));
        egui::Frame::new().fill(PANEL).corner_radius(7).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
            ui.columns(4, |cols| {
                stat(&mut cols[0], "Decoded FPS", &format!("{:.1} / {}", self.receive_fps, self.displayed_settings.fps));
                stat(&mut cols[1], "Capture → decode p95", &latency);
                stat(&mut cols[2], "UDP attempted rate", &format!("{:.1} Mb/s", self.wire_mbps));
                stat(&mut cols[3], "Encoder target", &rate);
            });
            ui.add_space(8.0);
            ui.separator();
            ui.label(RichText::new(format!(
                "Sent {}  ·  Decoded {}  ·  Dropped packets {}  ·  Repaired strips {}  ·  Expired strips {}  ·  Decode errors {}  ·  Feedback loss {:.1}‰  ·  Jitter {} µs",
                m.sent, m.decoded, m.dropped, m.repaired, m.expired, m.decode_errors, f64::from(m.loss), m.jitter,
            )).color(MUTED));
        });
    }
    fn debug_panel(&self, ui: &mut egui::Ui) {
        let debug = &self.metrics.debug;
        let millis = |value: Duration| format!("{:.1} ms", value.as_secs_f64() * 1000.0);
        let timing = |stage: &crate::diagnostics::Timing| {
            stage
                .latest_and_p95()
                .map_or_else(unavailable, |(latest, p95)| {
                    format!(
                        "{:.1} / {:.1} ms",
                        latest.as_secs_f64() * 1000.0,
                        p95.as_secs_f64() * 1000.0
                    )
                })
        };
        let count = |value: Option<u64>| value.map_or_else(unavailable, |v| v.to_string());
        let config = debug.recommendation;
        let frame = debug.frame;

        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(7)
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.columns(3, |columns| {
                    let ui = &mut columns[0];
                    ui.strong("Frame timing");
                    ui.label(RichText::new("Latest / p95 · up to 240 samples").color(MUTED));
                    debug_rows(
                        ui,
                        "timings",
                        &[
                            ("Source read", timing(&debug.source)),
                            ("Encode", timing(&debug.encode)),
                            (
                                if self.displayed_settings.software_codec.is_some() {
                                    "Encode + send"
                                } else {
                                    "Send + feedback poll"
                                },
                                timing(&debug.send),
                            ),
                            ("Decode", timing(&debug.decode)),
                            (
                                "Source format",
                                debug.input_format.clone().unwrap_or_else(unavailable),
                            ),
                        ],
                    );

                    let ui = &mut columns[1];
                    ui.strong("UDP and recovery");
                    ui.label(RichText::new("Current session counters").color(MUTED));
                    debug_rows(
                        ui,
                        "transport",
                        &[
                            (
                                "Packets attempted / received",
                                format!(
                                    "{} / {}",
                                    count(debug.tx.map(|tx| tx.packets_sent)),
                                    count(debug.rx.map(|rx| rx.datagrams_received))
                                ),
                            ),
                            (
                                "Feedback received / sent",
                                format!(
                                    "{} / {}",
                                    count(debug.tx.map(|tx| tx.feedback_received)),
                                    count(debug.rx.map(|rx| rx.feedback_sent))
                                ),
                            ),
                            (
                                "Feedback age",
                                debug
                                    .feedback_at
                                    .map_or_else(unavailable, |at| millis(at.elapsed())),
                            ),
                            (
                                "IDR requests / sent",
                                format!(
                                    "{} / {}",
                                    count(debug.tx.map(|tx| tx.stale_idr_requests)),
                                    count(debug.idr.map(|(total, _)| total))
                                ),
                            ),
                            (
                                "Rejected control TX / RX",
                                format!(
                                    "{} / {}",
                                    count(debug.tx.map(|tx| tx.control_rejected)),
                                    count(debug.rx.map(|rx| rx.control_rejected))
                                ),
                            ),
                            (
                                "Handshake TX / RX",
                                format!(
                                    "{} / {}",
                                    debug.tx.map_or_else(unavailable, |tx| millis(
                                        tx.handshake_duration
                                    )),
                                    debug.rx.map_or_else(unavailable, |rx| millis(
                                        rx.handshake_duration
                                    ))
                                ),
                            ),
                        ],
                    );

                    let ui = &mut columns[2];
                    ui.strong("Rate and frame");
                    ui.label(RichText::new("Controller and latest frame").color(MUTED));
                    debug_rows(
                        ui,
                        "rate",
                        &[
                            (
                                "Pacing / FEC",
                                format!(
                                    "{} · {}",
                                    debug
                                        .pacing_mbps
                                        .map_or_else(unavailable, |value| format!("{value} Mb/s")),
                                    debug.fec.map_or_else(unavailable, fec_label),
                                ),
                            ),
                            (
                                "Last AU pacing / misses",
                                format!(
                                    "{} / {}",
                                    debug
                                        .last_unit_pacing_mbps
                                        .map_or_else(unavailable, |rate| format!("{rate} Mb/s")),
                                    count(debug.deadline_misses),
                                ),
                            ),
                            (
                                "Coded frame / AU cap",
                                format!(
                                    "{} / {} KiB",
                                    frame.map_or_else(unavailable, |f| format!(
                                        "{:.1}",
                                        ratio(f.coded_bytes as u64, 1024.0)
                                    )),
                                    debug
                                        .access_unit_limit
                                        .map_or_else(unavailable, |bytes| (bytes / 1024)
                                            .to_string())
                                ),
                            ),
                            (
                                "TX frame / RX frame",
                                format!(
                                    "{} / {}",
                                    count(frame.map(|f| u64::from(f.frame_id))),
                                    count(debug.rx_frame.map(|(id, _)| u64::from(id)))
                                ),
                            ),
                            (
                                "RX PTS · 90 kHz",
                                count(debug.rx_frame.map(|(_, pts)| u64::from(pts))),
                            ),
                            (
                                "Latest frame / downshift",
                                format!(
                                    "{} / {}",
                                    debug.idr.map_or("—", |(_, idr)| if idr {
                                        "IDR"
                                    } else {
                                        "Inter"
                                    }),
                                    config.map_or("—", |rate| if rate.reduce_resolution {
                                        "Suggested"
                                    } else {
                                        "No"
                                    })
                                ),
                            ),
                        ],
                    );
                });
            });
    }
}

#[allow(clippy::cast_precision_loss)]
fn ratio(count: u64, elapsed: f64) -> f64 {
    count as f64 / elapsed
}

fn source_name(path: Option<&str>) -> Option<&str> {
    Path::new(path?).file_name()?.to_str()
}

fn unavailable() -> String {
    "—".to_owned()
}

fn fec_label(fec: prism_sdk::FecMode) -> String {
    match fec {
        prism_sdk::FecMode::StripXor => "Strip XOR".to_owned(),
        prism_sdk::FecMode::BurstXor {
            group_size,
            interleaved,
        } => {
            let order = if interleaved { "interleaved" } else { "block" };
            format!("G{} {order}", group_size.count())
        }
    }
}

fn debug_rows(ui: &mut egui::Ui, grid: &str, rows: &[(&str, String)]) {
    ui.add_space(6.0);
    egui::Grid::new(grid)
        .num_columns(2)
        .spacing(egui::vec2(10.0, 4.0))
        .show(ui, |ui| {
            for (key, value) in rows {
                ui.label(RichText::new(*key).size(12.0).color(MUTED));
                ui.label(RichText::new(value).monospace().size(12.0).color(TEXT));
                ui.end_row();
            }
        });
}

fn stat(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(RichText::new(label).size(12.0).color(MUTED));
    ui.label(
        RichText::new(value)
            .size(23.0)
            .monospace()
            .strong()
            .color(TEXT),
    );
}

impl eframe::App for DemoApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        let capture_after = if self.seconds > 0 {
            (self.seconds / 2).clamp(1, 4)
        } else {
            3
        };
        if self.received.texture.is_some()
            && self.opened.elapsed() >= Duration::from_secs(capture_after)
            && let Some(path) = self.screenshot.take()
        {
            let result = Arc::clone(&self.screenshot_result);
            ctx.request_screenshot(move |image| {
                *result.lock().unwrap() = Some(write_screenshot(&path, &image));
            });
        }
        if self.seconds > 0 && self.opened.elapsed().as_secs() >= self.seconds {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        let interval = if ctx.input(|input| input.viewport().occluded == Some(true)) {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(16)
        };
        ctx.request_repaint_after(interval);
    }

    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BASE)
                    .inner_margin(egui::Margin::same(18)),
            )
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Prism Live Demo")
                            .size(27.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (status, color) = self.session_state();
                        ui.label(RichText::new(status).strong().color(color));
                        ui.label(RichText::new("UDP loopback").color(MUTED));
                        ui.checkbox(&mut self.show_debug, "Debug");
                    });
                });
                ui.add_space(12.0);
                self.controls(ui);
                if let Some(error) = &self.metrics.error {
                    ui.add_space(8.0);
                    ui.label(RichText::new(error).color(ERROR));
                }
                ui.add_space(16.0);
                let (w, h) = self.displayed_settings.resolution.dimensions();
                let input = source_name(self.displayed_settings.input.as_deref())
                    .unwrap_or("Moving test pattern");
                let received = self.metrics.actual_size.map_or_else(
                    || "Waiting for decode".to_owned(),
                    |(width, height)| format!("{width} × {height} decoded · scaled preview"),
                );
                let reserve = if self.show_debug { 365.0 } else { 158.0 };
                let height = (ui.available_height() - reserve)
                    .min(ui.available_width() * 0.28)
                    .max(96.0);
                ui.columns(2, |cols| {
                    self.source.show(
                        &mut cols[0],
                        "Source",
                        &format!("{input} · {w} × {h}"),
                        height,
                    );
                    self.received
                        .show(&mut cols[1], "Received", &received, height);
                });
                ui.add_space(15.0);
                self.details(ui);
                if self.show_debug {
                    ui.add_space(10.0);
                    self.debug_panel(ui);
                }
            });
    }
}

impl Drop for DemoApp {
    fn drop(&mut self) {
        let m = &self.metrics;
        self.timed_success
            .store(m.decoded > 0 && m.error.is_none(), Relaxed);
        if let Some(run) = &self.run {
            run.stop();
        }
        eprintln!(
            "Prism Live Demo {}: sent={} decoded={} size={:?} decoded_fps={:.1} p95_ms={:?} errors={}",
            self.displayed_settings.resolution.label(),
            m.sent,
            m.decoded,
            m.actual_size,
            self.receive_fps,
            self.p95(),
            m.decode_errors,
        );
    }
}

fn write_screenshot(path: &Path, image: &egui::ColorImage) -> Result<(), String> {
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("Open screenshot file: {e}"))?;
    let mut png = png::Encoder::new(
        file,
        image.resolution()[0] as u32,
        image.resolution()[1] as u32,
    );
    png.set_color(png::ColorType::Rgba);
    png.set_depth(png::BitDepth::Eight);
    let pixels: Vec<_> = image.pixels().iter().flat_map(Color32::to_array).collect();
    png.write_header()
        .and_then(|mut writer| writer.write_image_data(&pixels))
        .map_err(|e| format!("Write screenshot: {e}"))?;
    eprintln!("Screenshot saved to {}", path.display());
    Ok(())
}

pub(crate) fn run(settings: Settings, seconds: u64) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 900.0])
            .with_min_inner_size([1060.0, 720.0])
            .with_title("Prism Live Demo")
            .with_active(true),
        ..Default::default()
    };
    let timed_success = Arc::new(AtomicBool::new(false));
    let wants_screenshot = settings.screenshot.is_some();
    let screenshot = Arc::new(Mutex::new(None));
    let window_screenshot = Arc::clone(&screenshot);
    let window_success = Arc::clone(&timed_success);
    eframe::run_native(
        "Prism Live Demo",
        options,
        Box::new(move |cc| {
            let mut visuals = egui::Visuals::dark();
            visuals.override_text_color = Some(TEXT);
            visuals.selection.bg_fill = Color32::from_rgb(39, 88, 75);
            visuals.widgets.inactive.bg_fill = PANEL;
            visuals.widgets.inactive.weak_bg_fill = PANEL;
            visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, EDGE);
            visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(43, 56, 59);
            visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            cc.egui_ctx.set_visuals_of(egui::Theme::Dark, visuals);
            Ok(Box::new(DemoApp::new(
                settings,
                seconds,
                window_success,
                window_screenshot,
            )))
        }),
    )
    .map_err(|e| e.to_string())?;
    if seconds > 0 && !timed_success.load(Relaxed) {
        return Err("Timed test ended without a successful receive session".into());
    }
    if wants_screenshot {
        screenshot
            .lock()
            .unwrap()
            .take()
            .ok_or("No screenshot was captured")??;
    }
    Ok(())
}
