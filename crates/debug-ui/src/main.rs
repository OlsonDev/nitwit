//! Settings + debug window, via `egui`/`eframe`.
//!
//! Left side: the config sliders (same thing the daemon reads live via its
//! own file watcher). Right side: the two averaging pyramids — ambient
//! (webcam, software box-filter) and screen content (GPU mip chain) — each
//! shown as a handful of evenly-spaced grayscale stages, first (full-res) to
//! last (1x1), scaled to a common display size.
//!
//! Both pyramids are sampled by *this* process independently of whatever
//! daemon is running — its own webcam open and its own portal/PipeWire/
//! Vulkan session, not a look into the real daemon's live pipeline. Wiring
//! this panel up to the actual running daemon's own capture instead (so
//! what's shown is exactly what's driving the real brightness decision)
//! needs some form of IPC between the two processes and is a reasonable
//! follow-up, not done here.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use nitwit_common::{Config, GrayThumb};
use nitwit_daemon::capture::LiveScreenCapture;
use nitwit_daemon::webcam;

const THUMB_DISPLAY_SIZE: f32 = 120.0;
const WEBCAM_REFRESH: Duration = Duration::from_secs(1);

struct App {
    config: Config,

    webcam_thumbs: Arc<Mutex<Vec<GrayThumb>>>,
    screen_capture: Arc<Mutex<Option<LiveScreenCapture>>>,
    screen_starting: bool,

    webcam_textures: Vec<egui::TextureHandle>,
    screen_textures: Vec<egui::TextureHandle>,
    last_screen_poll: Instant,
}

impl App {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            config: Config::load()?,
            webcam_thumbs: Arc::new(Mutex::new(Vec::new())),
            screen_capture: Arc::new(Mutex::new(None)),
            screen_starting: false,
            webcam_textures: Vec::new(),
            screen_textures: Vec::new(),
            last_screen_poll: Instant::now(),
        })
    }

    fn save_config(&self) {
        if let Err(e) = self.config.save() {
            eprintln!("nitwit-debug-ui: failed to save config: {e:#}");
        }
    }

    /// Starts a background thread that keeps `self.webcam_thumbs` refreshed.
    /// No portal/picker dialog involved — just repeatedly opening the webcam
    /// — so this is safe to always run while the window is open.
    fn start_webcam_refresh(&self, ctx: egui::Context) {
        let thumbs = Arc::clone(&self.webcam_thumbs);
        std::thread::spawn(move || loop {
            match webcam::capture_debug_pyramid() {
                Ok(pyramid) => {
                    *thumbs.lock().unwrap() = pyramid;
                    ctx.request_repaint();
                }
                Err(e) => eprintln!("nitwit-debug-ui: webcam debug capture failed: {e:#}"),
            }
            std::thread::sleep(WEBCAM_REFRESH);
        });
    }

    /// Starts the screen capture pipeline in debug mode on a background
    /// thread. **Shows the screen-share picker dialog.**
    fn start_screen_capture(&mut self, ctx: egui::Context) {
        self.screen_starting = true;
        let slot = Arc::clone(&self.screen_capture);
        std::thread::spawn(move || {
            match LiveScreenCapture::start_debug() {
                Ok(capture) => *slot.lock().unwrap() = Some(capture),
                Err(e) => eprintln!("nitwit-debug-ui: starting screen capture failed: {e:#}"),
            }
            ctx.request_repaint();
        });
    }
}

/// Uploads `thumbs` as egui textures, reusing `cache` slot-for-slot so a
/// texture is only re-allocated (not just re-written) when its size changes.
fn upload_thumbnails(
    ctx: &egui::Context,
    name: &str,
    thumbs: &[GrayThumb],
    cache: &mut Vec<egui::TextureHandle>,
) {
    cache.truncate(thumbs.len());
    for (i, thumb) in thumbs.iter().enumerate() {
        let image = egui::ColorImage::from_gray(
            [thumb.width as usize, thumb.height as usize],
            &thumb.pixels,
        );
        if let Some(existing) = cache.get_mut(i) {
            existing.set(image, egui::TextureOptions::LINEAR);
        } else {
            cache.push(ctx.load_texture(
                format!("{name}-{i}"),
                image,
                egui::TextureOptions::LINEAR,
            ));
        }
    }
}

fn thumbnail_row(ui: &mut egui::Ui, label: &str, textures: &[egui::TextureHandle]) {
    ui.label(label);
    ui.horizontal(|ui| {
        if textures.is_empty() {
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(THUMB_DISPLAY_SIZE, THUMB_DISPLAY_SIZE),
                egui::Sense::hover(),
            );
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::DARK_GRAY);
        }
        for tex in textures {
            let aspect = tex.aspect_ratio();
            let size = if aspect >= 1.0 {
                egui::vec2(THUMB_DISPLAY_SIZE, THUMB_DISPLAY_SIZE / aspect)
            } else {
                egui::vec2(THUMB_DISPLAY_SIZE * aspect, THUMB_DISPLAY_SIZE)
            };
            ui.add(egui::Image::new(tex).fit_to_exact_size(size));
        }
    });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::SidePanel::left("config_panel").show(ctx, |ui| {
            ui.heading("Nitwit");

            let mut changed = false;
            changed |= ui.checkbox(&mut self.config.enabled, "Enabled").changed();

            ui.separator();
            ui.label("Brightness range");
            changed |= ui
                .add(
                    egui::Slider::new(&mut self.config.min_brightness_frac, 0.0..=1.0)
                        .text("min fraction"),
                )
                .changed();
            changed |= ui
                .add(
                    egui::Slider::new(&mut self.config.max_brightness_frac, 0.0..=1.0)
                        .text("max fraction"),
                )
                .changed();
            changed |= ui
                .add(
                    egui::Slider::new(&mut self.config.bias, 0.2..=1.5)
                        .text("bias (temporary dimmer/brighter)"),
                )
                .changed();

            ui.separator();
            ui.label("Responsiveness");
            changed |= ui
                .add(
                    egui::Slider::new(&mut self.config.ema_alpha, 0.05..=1.0)
                        .text("smoothing (ema_alpha)"),
                )
                .changed();

            ui.separator();
            ui.label("Battery behavior");
            changed |= ui
                .add(
                    egui::Slider::new(&mut self.config.battery_low_pct, 0.0..=100.0)
                        .text("throttle below %"),
                )
                .changed();
            changed |= ui
                .add(
                    egui::Slider::new(&mut self.config.low_battery_sleep_pct, 0.0..=100.0)
                        .text("sleep below %"),
                )
                .changed();
            changed |= ui
                .add(
                    egui::Slider::new(&mut self.config.resume_pct, 0.0..=100.0).text("resume at %"),
                )
                .changed();

            if changed {
                self.save_config();
            }
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Debug: averaging pyramids");
            ui.label("Each row: full-res \u{2192} a few intermediate box-filter steps \u{2192} final 1x1, all scaled to the same size.");
            ui.add_space(8.0);

            let webcam_thumbs = self.webcam_thumbs.lock().unwrap().clone();
            upload_thumbnails(ctx, "webcam", &webcam_thumbs, &mut self.webcam_textures);
            thumbnail_row(ui, "Ambient (webcam)", &self.webcam_textures);

            ui.add_space(16.0);

            if self.screen_starting && self.last_screen_poll.elapsed() > Duration::from_millis(150) {
                self.last_screen_poll = Instant::now();
                if let Some(capture) = self.screen_capture.lock().unwrap().as_ref() {
                    let screen_thumbs = capture.debug_thumbnails();
                    upload_thumbnails(ctx, "screen", &screen_thumbs, &mut self.screen_textures);
                }
                ctx.request_repaint_after(Duration::from_millis(150));
            }
            ui.label("Screen content");
            if !self.screen_starting {
                if ui.button("Start screen capture (shows the share picker)").clicked() {
                    self.start_screen_capture(ctx.clone());
                }
            } else if self.screen_textures.is_empty() {
                ui.label("waiting for the first frame\u{2026}");
            } else {
                ui.horizontal(|ui| {
                    for tex in &self.screen_textures {
                        let aspect = tex.aspect_ratio();
                        let size = if aspect >= 1.0 {
                            egui::vec2(THUMB_DISPLAY_SIZE, THUMB_DISPLAY_SIZE / aspect)
                        } else {
                            egui::vec2(THUMB_DISPLAY_SIZE * aspect, THUMB_DISPLAY_SIZE)
                        };
                        ui.add(egui::Image::new(tex).fit_to_exact_size(size));
                    }
                });
            }
        });

        ctx.request_repaint_after(WEBCAM_REFRESH);
    }
}

fn main() -> eframe::Result<()> {
    let app = App::new().expect("loading config");
    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "Nitwit — Settings & Debug",
        options,
        Box::new(|cc| {
            app.start_webcam_refresh(cc.egui_ctx.clone());
            Ok(Box::new(app))
        }),
    )
}
