//! Settings + debug window, via `egui`/`eframe`.
//!
//! Top row: "Brightness" and its sliders anchored top-left, Enabled anchored
//! top-right. The rest of the sliders follow below, full width, sections
//! separated by extra spacing rather than rules. At the bottom, a
//! "Captured brightness" label + Connect/Disconnect button row, then a
//! 5-column grid of grayscale averaging-pyramid thumbnails — webcam stages
//! on top, the matching screen-content stages below, first (full-res) to
//! last (1x1). Both sections are auto-sizing panels (not a fixed-height
//! central panel), and the window's height is kept in sync with their
//! combined natural height every frame, so there's never leftover blank
//! space at the bottom or between them.
//!
//! The thumbnail data comes from the real daemon's own capture pipeline
//! over a shared-memory region (`nitwit_common::debug_shm`), not from a
//! separate capture session here — the Connect button just sets a flag in
//! that same region asking the daemon to bother computing the extra data;
//! Disconnect (or closing this window) clears it, and the daemon goes back
//! to its cheap production-only path.

use std::time::{Duration, Instant};

use eframe::egui;
use nitwit_common::debug_shm::DebugShm;
use nitwit_common::{Config, GrayThumb};

// 5 columns, 4 gaps of GRID_SPACING, PANEL_MARGIN on each side: chosen so
// the tiles exactly fill WINDOW_SIZE.x's width with no leftover gap.
const TILE_SIZE: egui::Vec2 = egui::Vec2::new(128.0, 96.0);
const GRID_SPACING: f32 = 6.0;
const BUTTON_WIDTH: f32 = 100.0;
const VALUE_WIDTH: f32 = 60.0;
// Forces the slider, value box, and label in each row to the same allocated
// height, so they center evenly — left to their own defaults, a Slider and
// a DragValue render at subtly different heights and look misaligned.
const ROW_HEIGHT: f32 = 24.0;
const TOP_GAP: f32 = 24.0;
const SECTION_GAP: f32 = 16.0; // matches 2 * PANEL_MARGIN, the gap across the panel seam
const PANEL_MARGIN: f32 = 8.0;
const WINDOW_SIZE: egui::Vec2 = egui::Vec2::new(680.0, 580.0);
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Section/panel headers ("Brightness", "Captured brightness", ...) — a bit
/// larger than input labels, to read as headers.
const HEADER_SIZE: f32 = 20.0;
/// Everything else: slider labels, the checkbox, the button.
const BODY_SIZE: f32 = 16.0;

/// Scales up the whole UI's default text sizes (egui's defaults read small
/// on a modern display) and establishes the header/body size split.
fn configure_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    for (text_style, font_id) in style.text_styles.iter_mut() {
        match text_style {
            egui::TextStyle::Heading => font_id.size = HEADER_SIZE,
            egui::TextStyle::Small => font_id.size = BODY_SIZE - 2.0,
            _ => font_id.size = BODY_SIZE,
        }
    }
    ctx.set_style(style);
}

/// A section/panel header, in [`HEADER_SIZE`] rather than the default body size.
fn heading(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(HEADER_SIZE));
}

struct App {
    config: Config,

    shm: Option<DebugShm>,
    connected: bool,
    last_poll: Instant,

    webcam_textures: Vec<egui::TextureHandle>,
    screen_textures: Vec<egui::TextureHandle>,

    /// The window height we last asked for — compared each frame against
    /// the panels' combined natural height so the window can be resized to
    /// match exactly (see [`eframe::App::update`]).
    window_height: f32,
}

impl App {
    fn new() -> anyhow::Result<Self> {
        let shm = match DebugShm::open() {
            Ok(shm) => Some(shm),
            Err(e) => {
                eprintln!("nitwit-debug-ui: debug shared memory unavailable (is the daemon running?): {e:#}");
                None
            }
        };
        Ok(Self {
            config: Config::load()?,
            shm,
            connected: false,
            last_poll: Instant::now() - POLL_INTERVAL,
            webcam_textures: Vec::new(),
            screen_textures: Vec::new(),
            window_height: WINDOW_SIZE.y,
        })
    }

    fn save_config(&self) {
        if let Err(e) = self.config.save() {
            eprintln!("nitwit-debug-ui: failed to save config: {e:#}");
        }
    }

    fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
        if let Some(shm) = &self.shm {
            shm.set_debug_requested(connected);
        }
        if !connected {
            // Otherwise the grid would keep showing the last frame seen
            // before disconnecting, which looks live but isn't.
            self.webcam_textures.clear();
            self.screen_textures.clear();
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(shm) = &self.shm {
            shm.set_debug_requested(false);
        }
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

/// One grid cell: a fixed `TILE_SIZE` rectangle — every tile the same size
/// (not square, since the last, 1x1 stage shouldn't be stretched into one),
/// stretched to fit regardless of its source aspect ratio (`fit_to_exact_size`
/// alone still preserves aspect ratio and letterboxes — has to be told not to).
fn thumbnail_cell(ui: &mut egui::Ui, tex: Option<&egui::TextureHandle>) {
    match tex {
        Some(tex) => {
            ui.add(
                egui::Image::new(tex)
                    .fit_to_exact_size(TILE_SIZE)
                    .maintain_aspect_ratio(false),
            );
        }
        None => {
            let (rect, _) = ui.allocate_exact_size(TILE_SIZE, egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::DARK_GRAY);
        }
    }
}

/// An integer-percent slider over an underlying `0.0..=1.0` fraction field,
/// clamped to `range` so (for instance) Min can't be dragged past Max. Paired
/// with a fixed-width, independently editable value display — a plain
/// `Slider` sizes its own value text to its content, so rows with different
/// digit counts ("50%" vs "100%") don't line up otherwise.
fn percent_fraction_slider(
    ui: &mut egui::Ui,
    value: &mut f64,
    label: &str,
    range: std::ops::RangeInclusive<i32>,
) -> bool {
    let mut pct = (*value * 100.0).round() as i32;
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = ROW_HEIGHT;
        changed |= ui
            .add(
                egui::Slider::new(&mut pct, range.clone())
                    .integer()
                    .show_value(false),
            )
            .changed();
        changed |= ui
            .add_sized(
                [VALUE_WIDTH, ROW_HEIGHT],
                egui::DragValue::new(&mut pct).range(range).suffix("%"),
            )
            .changed();
        ui.label(label);
    });
    if changed {
        *value = pct as f64 / 100.0;
    }
    changed
}

/// An integer-percent slider over an underlying `0.0..=100.0` field.
fn percent_slider(ui: &mut egui::Ui, value: &mut f64, label: &str) -> bool {
    let mut pct = value.round() as i32;
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = ROW_HEIGHT;
        changed |= ui
            .add(
                egui::Slider::new(&mut pct, 0..=100)
                    .integer()
                    .show_value(false),
            )
            .changed();
        changed |= ui
            .add_sized(
                [VALUE_WIDTH, ROW_HEIGHT],
                egui::DragValue::new(&mut pct).range(0..=100).suffix("%"),
            )
            .changed();
        ui.label(label);
    });
    if changed {
        *value = pct as f64;
    }
    changed
}

/// A plain decimal slider (bias, smoothing), with the same fixed-width value
/// display as the percent sliders.
fn decimal_slider(
    ui: &mut egui::Ui,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    label: &str,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = ROW_HEIGHT;
        changed |= ui
            .add(egui::Slider::new(value, range.clone()).show_value(false))
            .changed();
        changed |= ui
            .add_sized(
                [VALUE_WIDTH, ROW_HEIGHT],
                egui::DragValue::new(value)
                    .range(range)
                    .speed(0.01)
                    .fixed_decimals(2),
            )
            .changed();
        ui.label(label);
    });
    changed
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.connected && self.last_poll.elapsed() >= POLL_INTERVAL {
            self.last_poll = Instant::now();
            if let Some(shm) = &self.shm {
                let (_, webcam_thumbs, _, screen_thumbs) = shm.read_snapshot();
                upload_thumbnails(ctx, "webcam", &webcam_thumbs, &mut self.webcam_textures);
                upload_thumbnails(ctx, "screen", &screen_thumbs, &mut self.screen_textures);
            }
        }

        let panel_frame = egui::Frame::side_top_panel(&ctx.style())
            .inner_margin(egui::Margin::same(PANEL_MARGIN));

        let settings = egui::TopBottomPanel::top("settings_panel")
            .frame(panel_frame)
            .show_separator_line(false)
            .show(ctx, |ui| {
                let mut changed = false;

                // Checkbox placed first in a right-to-left row lands flush
                // against the real content edge (same margin as everywhere
                // else); the sliders column placed after it then fills
                // whatever width remains, with no manual width math needed.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    changed |= ui.checkbox(&mut self.config.enabled, "Enabled").changed();
                    ui.add_space(TOP_GAP);

                    ui.vertical(|ui| {
                        heading(ui, "Brightness");
                        let max_pct = (self.config.max_brightness_frac * 100.0).round() as i32;
                        let min_pct = (self.config.min_brightness_frac * 100.0).round() as i32;
                        changed |= percent_fraction_slider(
                            ui,
                            &mut self.config.min_brightness_frac,
                            "Minimum",
                            0..=max_pct,
                        );
                        changed |= percent_fraction_slider(
                            ui,
                            &mut self.config.max_brightness_frac,
                            "Maximum",
                            min_pct..=100,
                        );
                        changed |= decimal_slider(
                            ui,
                            &mut self.config.bias,
                            0.2..=1.5,
                            "Bias (Dim ↔ Bright)",
                        );
                    });
                });

                ui.add_space(SECTION_GAP);
                heading(ui, "Responsiveness");
                changed |= decimal_slider(ui, &mut self.config.ema_alpha, 0.05..=1.0, "Smoothing");

                ui.add_space(SECTION_GAP);
                heading(ui, "Battery behavior");
                changed |= percent_slider(ui, &mut self.config.battery_low_pct, "Throttle below");
                changed |=
                    percent_slider(ui, &mut self.config.low_battery_sleep_pct, "Sleep below");
                changed |= percent_slider(ui, &mut self.config.resume_pct, "Resume at");

                if changed {
                    self.save_config();
                }
            });

        let debug = egui::TopBottomPanel::bottom("debug_panel")
            .frame(panel_frame)
            .show_separator_line(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    heading(ui, "Captured brightness");
                    let remaining = (ui.available_width() - BUTTON_WIDTH).max(0.0);
                    ui.add_space(remaining);
                    let label = if self.connected {
                        "Disconnect"
                    } else {
                        "Connect"
                    };
                    let button = egui::Button::new(label).min_size(egui::vec2(BUTTON_WIDTH, 0.0));
                    if ui.add_enabled(self.shm.is_some(), button).clicked() {
                        self.set_connected(!self.connected);
                    }
                });
                ui.add_space(GRID_SPACING);

                egui::Grid::new("thumb_grid")
                    .num_columns(5)
                    .spacing([GRID_SPACING, GRID_SPACING])
                    .show(ui, |ui| {
                        for i in 0..5 {
                            thumbnail_cell(ui, self.webcam_textures.get(i));
                        }
                        ui.end_row();
                        for i in 0..5 {
                            thumbnail_cell(ui, self.screen_textures.get(i));
                        }
                        ui.end_row();
                    });
            });

        // Keeps the window's height matched to what the two panels actually
        // need, instead of a guessed constant — otherwise any mismatch
        // shows up as extra blank space, or clipping, at the bottom.
        //
        // The window is created resizable (see `main`) because some
        // compositors silently ignore InnerSize requests on a
        // non-resizable window; locking min == max == the current target
        // size every frame keeps the user from dragging it anyway.
        let needed_height = settings.response.rect.height() + debug.response.rect.height();
        if (needed_height - self.window_height).abs() > 0.5 {
            self.window_height = needed_height;
        }
        let size = egui::vec2(WINDOW_SIZE.x, self.window_height);
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(size));
        ctx.send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(size));

        if self.connected {
            ctx.request_repaint_after(POLL_INTERVAL);
        }
    }

    /// eframe's default is a near-black, semi-transparent gray — meant for
    /// window shadows, not an opaque window — so any sub-pixel seam between
    /// panels (there's one between the two here) shows it through as a
    /// faint dark line. Matching it to the panel fill makes seams invisible.
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }
}

fn main() -> eframe::Result<()> {
    let app = App::new().expect("loading config");
    let options = eframe::NativeOptions {
        // Left resizable at the OS level: some compositors ignore runtime
        // InnerSize requests on a non-resizable window. `update` pins
        // min == max inner size every frame instead, which still stops the
        // user from dragging it.
        viewport: egui::ViewportBuilder::default().with_inner_size(WINDOW_SIZE),
        ..Default::default()
    };
    eframe::run_native(
        "Nitwit",
        options,
        Box::new(|cc| {
            configure_style(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}
