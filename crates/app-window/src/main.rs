//! Settings + captured-brightness window, via `egui`/`eframe`.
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
//! over a shared-memory region (`nitwit_common::captured_brightness_shm`),
//! not from a separate capture session here — the Connect button just sets a flag in
//! that same region asking the daemon to bother computing the extra data;
//! Disconnect (or closing this window) clears it, and the daemon goes back
//! to its cheap production-only path. Whether it was connected is
//! separately persisted to disk and restored on the next launch, so
//! reopening the window from the tray resumes rather than starts cold.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use nitwit_common::captured_brightness_shm::CapturedBrightnessShm;
use nitwit_common::{Config, ConfigWatcher, GrayThumb};

/// Single-instance mechanism: the first instance binds this socket and
/// listens on it; any later instance that finds it already bound (e.g. a
/// second "Open Nitwit" click from the tray while this window is still up)
/// just writes a byte to it, asking the running instance to focus itself,
/// and exits immediately without opening a second window.
fn show_socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    dir.join("nitwit-app-window.sock")
}

/// `Some(listener)` if this process should become the running instance (and
/// show its window); `None` if another instance is already running and has
/// been asked to show itself instead.
fn claim_single_instance() -> Option<UnixListener> {
    let path = show_socket_path();
    match UnixListener::bind(&path) {
        Ok(listener) => Some(listener),
        Err(_) => match UnixStream::connect(&path) {
            Ok(mut stream) => {
                let _ = stream.write_all(b"show");
                None
            }
            // The socket file is stale (left over from a process that
            // didn't exit cleanly) — nothing is actually listening, so
            // claim it ourselves.
            Err(_) => {
                let _ = std::fs::remove_file(&path);
                UnixListener::bind(&path).ok()
            }
        },
    }
}

/// The window now actually closes the process (rather than just hiding it),
/// so whether it was Connected has to be remembered across that exit — this
/// tiny file (not the main config, so it never triggers the daemon's config
/// reload) just holds "1" or is absent, and is re-read at the next launch to
/// decide whether to reconnect automatically.
fn connected_state_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    dir.join("nitwit-app-window.connected")
}

fn load_connected_state() -> bool {
    std::fs::read_to_string(connected_state_path()).is_ok_and(|s| s.trim() == "1")
}

fn save_connected_state(connected: bool) {
    if connected {
        let _ = std::fs::write(connected_state_path(), "1");
    } else {
        let _ = std::fs::remove_file(connected_state_path());
    }
}

/// Accepts "show" requests on `listener` for as long as the process lives,
/// setting `show_requested` and waking `ctx` so next frame notices it.
fn spawn_show_listener(listener: UnixListener, show_requested: Arc<AtomicBool>, ctx: egui::Context) {
    std::thread::Builder::new()
        .name("nitwit-app-window-show-listener".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4];
                let _ = stream.read(&mut buf);
                show_requested.store(true, Ordering::Relaxed);
                ctx.request_repaint();
            }
        })
        .expect("spawning show-request listener thread");
}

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

    shm: Option<CapturedBrightnessShm>,
    connected: bool,
    last_poll: Instant,

    webcam_textures: Vec<egui::TextureHandle>,
    screen_textures: Vec<egui::TextureHandle>,

    /// The window height we last asked for — compared each frame against
    /// the panels' combined natural height so the window can be resized to
    /// match exactly (see [`eframe::App::update`]).
    window_height: f32,

    /// Set by the show-request listener thread when another launch (e.g.
    /// from the tray) asks this hidden instance to show itself again.
    show_requested: Arc<AtomicBool>,

    /// Set by the config-file watcher when something else (the tray, or a
    /// second instance briefly claiming the socket) changes the config —
    /// so an open window reflects an edit made from the tray, not just the
    /// other way around. Replaced wholesale (not merged field-by-field) on
    /// each external change; applied, then cleared, once per frame.
    external_config: Arc<Mutex<Option<Config>>>,

    /// Keeps the config-file watcher thread alive; dropping it stops it.
    _config_watcher: Option<ConfigWatcher>,
}

impl App {
    fn new() -> anyhow::Result<Self> {
        let shm = match CapturedBrightnessShm::open() {
            Ok(shm) => Some(shm),
            Err(e) => {
                eprintln!(
                    "nitwit-app-window: captured-brightness shared memory unavailable (is the daemon running?): {e:#}"
                );
                None
            }
        };
        let mut app = Self {
            config: Config::load()?,
            shm,
            connected: false,
            last_poll: Instant::now() - POLL_INTERVAL,
            webcam_textures: Vec::new(),
            screen_textures: Vec::new(),
            window_height: WINDOW_SIZE.y,
            show_requested: Arc::new(AtomicBool::new(false)),
            external_config: Arc::new(Mutex::new(None)),
            _config_watcher: None,
        };
        // Closing the window now actually exits the process (see `update`),
        // so a reconnect on the next launch needs this to pick back up
        // where the last one left off, rather than always starting cold.
        if load_connected_state() {
            app.set_connected(true);
        }
        Ok(app)
    }

    fn save_config(&self) {
        if let Err(e) = self.config.save() {
            eprintln!("nitwit-app-window: failed to save config: {e:#}");
        }
    }

    fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
        save_connected_state(connected);
        if let Some(shm) = &self.shm {
            shm.set_captured_brightness_requested(connected);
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
            shm.set_captured_brightness_requested(false);
        }
        // Closing the window only hides it (see `update`), so this only
        // runs on an actual process exit — clean up the single-instance
        // socket so the next launch can bind it fresh.
        let _ = std::fs::remove_file(show_socket_path());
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
///
/// Returns whether the change is "committed" (drag released, or the typed
/// value box defocused) rather than whether the value merely changed this
/// frame — `*value` itself is still updated live on every frame for
/// responsive dragging, but callers should only write the config file to
/// disk on a committed change. Otherwise a single drag gesture writes the
/// file (and triggers the daemon's file-watch reload) dozens of times.
fn percent_fraction_slider(
    ui: &mut egui::Ui,
    value: &mut f64,
    label: &str,
    range: std::ops::RangeInclusive<i32>,
) -> bool {
    let mut pct = (*value * 100.0).round() as i32;
    let mut commit = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = ROW_HEIGHT;
        let slider = ui.add(
            egui::Slider::new(&mut pct, range.clone())
                .integer()
                .show_value(false),
        );
        let drag = ui.add_sized(
            [VALUE_WIDTH, ROW_HEIGHT],
            egui::DragValue::new(&mut pct).range(range).suffix("%"),
        );
        if slider.changed() || drag.changed() {
            *value = pct as f64 / 100.0;
        }
        commit = slider.drag_stopped() || drag.drag_stopped() || drag.lost_focus();
        ui.label(label);
    });
    commit
}

/// An integer-percent slider over an underlying `0.0..=100.0` field. See
/// [`percent_fraction_slider`] for what the returned bool means.
fn percent_slider(ui: &mut egui::Ui, value: &mut f64, label: &str) -> bool {
    let mut pct = value.round() as i32;
    let mut commit = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = ROW_HEIGHT;
        let slider = ui.add(
            egui::Slider::new(&mut pct, 0..=100)
                .integer()
                .show_value(false),
        );
        let drag = ui.add_sized(
            [VALUE_WIDTH, ROW_HEIGHT],
            egui::DragValue::new(&mut pct).range(0..=100).suffix("%"),
        );
        if slider.changed() || drag.changed() {
            *value = pct as f64;
        }
        commit = slider.drag_stopped() || drag.drag_stopped() || drag.lost_focus();
        ui.label(label);
    });
    commit
}

/// A plain decimal slider (bias, smoothing), with the same fixed-width value
/// display as the percent sliders. See [`percent_fraction_slider`] for what
/// the returned bool means.
fn decimal_slider(
    ui: &mut egui::Ui,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    label: &str,
) -> bool {
    let mut commit = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = ROW_HEIGHT;
        let slider = ui.add(egui::Slider::new(value, range.clone()).show_value(false));
        let drag = ui.add_sized(
            [VALUE_WIDTH, ROW_HEIGHT],
            egui::DragValue::new(value)
                .range(range)
                .speed(0.01)
                .fixed_decimals(2),
        );
        commit = slider.drag_stopped() || drag.drag_stopped() || drag.lost_focus();
        ui.label(label);
    });
    commit
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Closing the window actually closes it (and exits the process —
        // `Drop` cleans up the shared-memory flag and the single-instance
        // socket); whether it was Connected is separately persisted to
        // disk (see `set_connected`/`load_connected_state`) and restored on
        // the next launch, so reopening from the tray picks up where this
        // left off rather than always starting cold.
        //
        // This also covers a left-click/"Open Nitwit" while the window is
        // already open but unfocused — it asks this instance to focus
        // itself instead of opening a duplicate window. `Focus` is
        // documented to have no effect on Wayland (compositors deliberately
        // block apps from stealing focus); `RequestUserAttention` is sent
        // too, as the best available fallback there — it flashes/highlights
        // the window in the taskbar instead of silently doing nothing.
        if self.show_requested.swap(false, Ordering::Relaxed) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
        }

        // Pick up edits made elsewhere (e.g. the tray's bias submenu) while
        // this window is open — otherwise its sliders only ever reflect
        // whatever was loaded at startup.
        if let Some(cfg) = self.external_config.lock().unwrap().take() {
            self.config = cfg;
        }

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

        let captured_brightness_panel = egui::TopBottomPanel::bottom("captured_brightness_panel")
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
        let needed_height =
            settings.response.rect.height() + captured_brightness_panel.response.rect.height();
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
    let Some(listener) = claim_single_instance() else {
        eprintln!("nitwit-app-window: already running — asked it to show itself");
        return Ok(());
    };

    let mut app = App::new().expect("loading config");
    let show_requested = Arc::clone(&app.show_requested);
    let external_config = Arc::clone(&app.external_config);
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-512.png"))
        .expect("bundled icon-512.png should decode");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(WINDOW_SIZE)
            .with_icon(icon)
            // On Wayland there's no protocol for an app to push window-icon
            // bitmaps at runtime (unlike X11's _NET_WM_ICON, which `with_icon`
            // above covers) — the compositor instead matches this `app_id`
            // against an installed .desktop file's `Icon=` entry to decide
            // what the titlebar/taskbar shows. `with_icon` still matters for
            // X11 sessions and as the source `eframe` uses to derive this
            // one icon on platforms that do support runtime icons.
            .with_app_id("nitwit")
            // Disabling just the maximize button (while leaving the window
            // resizable) didn't remove the gap it left in the title bar —
            // this window manager apparently still reserves/grays out the
            // button's slot rather than omitting it. Back to non-resizable
            // at the OS level, matching how this looked before the tray
            // work; `update` still pins min == max inner size every frame
            // to auto-fit the content, which — on this WM, going by how it
            // behaved before this round of changes — doesn't need the
            // window to be nominally resizable to take effect.
            .with_resizable(false)
            .with_maximize_button(false),
        ..Default::default()
    };
    eframe::run_native(
        "Nitwit",
        options,
        Box::new(move |cc| {
            configure_style(&cc.egui_ctx);
            spawn_show_listener(listener, show_requested, cc.egui_ctx.clone());
            let ctx = cc.egui_ctx.clone();
            match Config::watch(move |cfg| {
                *external_config.lock().unwrap() = Some(cfg);
                ctx.request_repaint();
            }) {
                Ok(watcher) => app._config_watcher = Some(watcher),
                Err(e) => eprintln!("nitwit-app-window: couldn't watch config file: {e:#}"),
            }
            Ok(Box::new(app))
        }),
    )
}
