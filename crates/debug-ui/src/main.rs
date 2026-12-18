//! Settings + debug window, via `egui`/`eframe`.
//!
//! Right now this only edits the shared config file (the daemon picks up
//! changes live via its own file watcher) and shows a placeholder where the
//! live webcam-luma/mipmap visualizations will go. Actually streaming those
//! from the daemon into this process (shared memory, or a small debug D-Bus
//! interface) is future work — see the README's "Status" section.

use eframe::egui;
use nitwit_common::Config;

struct App {
    config: Config,
}

impl App {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            config: Config::load()?,
        })
    }

    fn save_config(&self) {
        if let Err(e) = self.config.save() {
            eprintln!("nitwit-debug-ui: failed to save config: {e:#}");
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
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
                .add(egui::Slider::new(&mut self.config.ema_alpha, 0.05..=1.0).text("smoothing (ema_alpha)"))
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
                    egui::Slider::new(&mut self.config.resume_pct, 0.0..=100.0)
                        .text("resume at %"),
                )
                .changed();

            if changed {
                self.save_config();
            }

            ui.separator();
            ui.label("Live preview (TODO: wire up real frame data from the daemon)");
            let (rect, _) = ui.allocate_exact_size(egui::vec2(160.0, 120.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 0.0, egui::Color32::DARK_GRAY);
        });
    }
}

fn main() -> eframe::Result<()> {
    let app = App::new().expect("loading config");
    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "Nitwit — Settings & Debug",
        options,
        Box::new(|_cc| Ok(Box::new(app))),
    )
}
