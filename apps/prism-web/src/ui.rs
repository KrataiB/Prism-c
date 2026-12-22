//! Native egui windows: the hub's slot view and the viewer's video player.

use std::sync::Arc;

use eframe::egui;

use crate::{Hub, status_fields};

struct HubApp {
    hub: Arc<Hub>,
}

impl eframe::App for HubApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let scheme = if self.hub.https { "https" } else { "http" };
        ui.heading("Prism video hub");
        ui.label(format!(
            "Open {scheme}://{}:{}/ on every device",
            self.hub.http_host, self.hub.http_port
        ));
        ui.label(format!(
            "Uptime: {} s",
            self.hub.started.elapsed().as_secs()
        ));
        ui.separator();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (slot, st) in self.hub.slots.iter().zip(&self.hub.status) {
                let (sender, viewer, fin, fout) = status_fields(st);
                ui.group(|ui| {
                    ui.heading(format!("Device slot {}", slot.index + 1));
                    ui.label(format!(
                        "Sender: {}  |  Viewer: {}  |  frames in/out: {fin}/{fout}",
                        connected(sender),
                        connected(viewer),
                    ));
                    ui.label(format!(
                        "UDP ports: sender {} · viewer {}",
                        slot.send_port, slot.view_port
                    ));
                    let host = &self.hub.http_host;
                    command(
                        ui,
                        &format!(
                            "prism-web send --peer {host}:{} --key-file <sender.key> --peer-pub {}",
                            slot.send_port, slot.hub_rx_public
                        ),
                    );
                    command(
                        ui,
                        &format!(
                            "prism-web view --hub {host}:{} --slot {} --key-file <viewer.key> --peer-pub {} --output ./stream.pxv",
                            self.hub.http_port,
                            slot.index,
                            slot.hub_tx_public
                        ),
                    );
                });
            }
        });
        // Counters change from the UDP threads, so repaint steadily.
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(500));
    }
}

fn connected(ok: bool) -> &'static str {
    if ok { "connected" } else { "waiting" }
}

fn command(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        if ui.small_button("copy").clicked() {
            ui.ctx().copy_text(text.to_owned());
        }
        ui.add(egui::Label::new(egui::RichText::new(text).monospace()).wrap());
    });
}

/// Opens the hub window on the calling (main) thread. Returns when it closes.
pub fn run(hub: Arc<Hub>) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([760.0, 640.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Prism video hub",
        options,
        Box::new(|_cc| Ok(Box::new(HubApp { hub }))),
    )
}

fn to_color_image(frame: &prism_sdk::VideoFrame) -> egui::ColorImage {
    let size = [usize::from(frame.width), usize::from(frame.height)];
    let mut pixels = Vec::with_capacity(size[0] * size[1]);
    for (pair, (&u, &v)) in frame
        .y
        .as_chunks::<2>()
        .0
        .iter()
        .zip(frame.u.iter().zip(&frame.v))
    {
        let u = f32::from(u) - 128.0;
        let v = f32::from(v) - 128.0;
        for &y in pair {
            let y = 1.164 * (f32::from(y) - 16.0);
            pixels.push(egui::Color32::from_rgb(
                (y + 1.596 * v).clamp(0.0, 255.0) as u8,
                (y - 0.392 * u - 0.813 * v).clamp(0.0, 255.0) as u8,
                (y + 2.017 * u).clamp(0.0, 255.0) as u8,
            ));
        }
    }
    egui::ColorImage::new(size, pixels)
}

#[cfg(test)]
#[test]
fn player_texture_keeps_pixel_order_and_opaque_alpha() {
    let frame = prism_sdk::VideoFrame::from_planes(
        2,
        2,
        vec![16, 126, 235, 16],
        vec![128; 2],
        vec![128; 2],
        0,
    )
    .unwrap();
    let image = to_color_image(&frame);
    assert_eq!(image.resolution(), [2, 2]);
    assert_eq!(
        image.pixels(),
        [
            egui::Color32::BLACK,
            egui::Color32::from_gray(128),
            egui::Color32::from_gray(254),
            egui::Color32::BLACK,
        ]
    );
}

/// The player owns its SDK receiver and drains queued frames with a zero
/// timeout on each repaint.
pub struct StreamSource {
    pub rx: prism_sdk::Receiver,
    pub max: u64,
    pub got: u64,
}

struct PlayerApp {
    source: StreamSource,
    texture: Option<egui::TextureHandle>,
}

impl eframe::App for PlayerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.heading("Prism viewer");
        ui.label(format!("Frames: {}/{}", self.source.got, self.source.max));
        let mut incoming = None;
        while self.source.got < self.source.max {
            match self.source.rx.recv_frame(0) {
                Ok(Some(frame)) => {
                    self.source.got += 1;
                    incoming = Some(frame.frame);
                }
                // Drain the backlog each repaint; a timeout ends this pass.
                Ok(None) | Err(prism_sdk::SdkError::Closed) => break,
                Err(e) => {
                    eprintln!("receive error: {e}");
                    self.source.max = self.source.got;
                    break;
                }
            }
        }
        if let Some(frame) = incoming {
            let image = to_color_image(&frame);
            match &mut self.texture {
                Some(tex) => tex.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.texture = Some(ui.ctx().load_texture(
                        "video",
                        image,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
        }
        if let Some(tex) = &self.texture {
            let avail = ui.available_size();
            ui.add(
                egui::Image::new(tex)
                    .max_size(avail)
                    .maintain_aspect_ratio(true),
            );
        }
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(16));
    }
}

/// Opens the video player window on the calling (main) thread and drives the
/// receiver inside it. Returns when the window closes.
pub fn show_stream(source: StreamSource) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 760.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Prism stream",
        options,
        Box::new(|_cc| {
            Ok(Box::new(PlayerApp {
                source,
                texture: None,
            }))
        }),
    )
}
