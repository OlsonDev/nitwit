//! System tray icon, via the `StatusNotifierItem` D-Bus protocol (no Qt/GTK
//! dependency). Toggling "Enabled" just writes the shared config file; the
//! daemon picks the change up on its own via its file watcher.

use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
use ksni::{Icon, MenuItem, ToolTip, Tray};
use nitwit_common::Config;

/// Bias range for the right-click "Bias" submenu — matches the app window's
/// bias slider (0.2..=1.5, 1.0 = normal).
const BIAS_MIN: f64 = 0.2;
const BIAS_MAX: f64 = 1.5;
/// Coarse step for the "jump far" values at both ends of the range.
const BIAS_COARSE_STEP: f64 = 0.1;
/// Fine step for the handful of values clustered close to the current bias.
const BIAS_FINE_STEP: f64 = 0.02;
/// How far on either side of the current bias the fine-step cluster reaches.
const BIAS_NEAR_SPAN: f64 = 0.1;

/// Sizes the bundled tray icon is pre-rasterized at (see `assets/icons/`) —
/// the host picks whichever best matches the panel's icon slot.
const TRAY_ICON_SIZES: [i32; 7] = [16, 22, 24, 32, 48, 64, 128];

const COLOR_ICON_DATA: [&[u8]; 7] = [
    include_bytes!("../assets/icons/color/tray_16.argb32"),
    include_bytes!("../assets/icons/color/tray_22.argb32"),
    include_bytes!("../assets/icons/color/tray_24.argb32"),
    include_bytes!("../assets/icons/color/tray_32.argb32"),
    include_bytes!("../assets/icons/color/tray_48.argb32"),
    include_bytes!("../assets/icons/color/tray_64.argb32"),
    include_bytes!("../assets/icons/color/tray_128.argb32"),
];

/// Builds the `Vec<Icon>` ksni wants from the bundled ARGB32 bytes above,
/// one entry per pre-rasterized size.
fn build_icons() -> Vec<Icon> {
    TRAY_ICON_SIZES
        .iter()
        .zip(COLOR_ICON_DATA.iter())
        .map(|(&size, &bytes)| Icon {
            width: size,
            height: size,
            data: bytes.to_vec(),
        })
        .collect()
}

struct NitwitTray {
    config: Config,
}

impl Tray for NitwitTray {
    fn id(&self) -> String {
        "nitwit".into()
    }

    fn title(&self) -> String {
        "Nitwit".into()
    }

    fn icon_name(&self) -> String {
        // Left empty on purpose: when both `icon_name` and `icon_pixmap` are
        // set, Plasma (and other SNI hosts) prefers a resolved theme-icon
        // name over the pixmap data, which silently defeated our custom
        // icon entirely. Leaving this blank forces hosts to fall back to
        // `icon_pixmap`, which is what actually renders our icon.
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        build_icons()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "Nitwit".into(),
            description: if self.config.enabled {
                format!("Enabled — Bias {:.2}", self.config.bias)
            } else {
                "Disabled".into()
            },
            ..Default::default()
        }
    }

    /// Primary activation — a single left click on most trays (confirmed
    /// against other tray apps on this system, not a double-click).
    fn activate(&mut self, _x: i32, _y: i32) {
        open_app_window();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let bias = self.config.bias;
        vec![
            StandardItem {
                label: "Open Nitwit".into(),
                activate: Box::new(|_: &mut Self| open_app_window()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: format!("Bias: {bias:.2}"),
                enabled: false,
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Reset to default".into(),
                activate: Box::new(|this: &mut NitwitTray| set_bias(this, 1.0)),
                ..Default::default()
            }
            .into(),
            bias_direction_submenu(bias, BiasDirection::Brighter).into(),
            bias_direction_submenu(bias, BiasDirection::Dimmer).into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: "Enabled".into(),
                checked: self.config.enabled,
                activate: Box::new(|this: &mut NitwitTray| {
                    this.config.enabled = !this.config.enabled;
                    if let Err(e) = this.config.save() {
                        eprintln!("nitwit-tray: failed to save config: {e:#}");
                    }
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Exit".into(),
                activate: Box::new(|_: &mut Self| std::process::exit(0)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Sets `bias` to an absolute value, clamped and rounded to the fine grid
/// (plain float arithmetic would otherwise drift, e.g. 0.30000000000000004).
fn set_bias(this: &mut NitwitTray, value: f64) {
    let rounded = (value / BIAS_FINE_STEP).round() * BIAS_FINE_STEP;
    this.config.bias = rounded.clamp(BIAS_MIN, BIAS_MAX);
    if let Err(e) = this.config.save() {
        eprintln!("nitwit-tray: failed to save config: {e:#}");
    }
}

#[derive(Clone, Copy)]
enum BiasDirection {
    Brighter,
    Dimmer,
}

fn bias_item(value: f64) -> MenuItem<NitwitTray> {
    StandardItem {
        label: format!("{value:.2}"),
        activate: Box::new(move |this: &mut NitwitTray| set_bias(this, value)),
        ..Default::default()
    }
    .into()
}

/// The "Brighter"/"Dimmer" submenus of absolute jump targets — the DBusMenu
/// protocol the tray speaks has no continuous slider widget, so this is the
/// closest stand-in for the app window's bias slider: a cluster of fine
/// 0.02-spaced values close to the current bias, for small adjustments,
/// plus coarse 0.1-spaced values further out, for big jumps. Each submenu
/// only lists values on its own side of `current` — the direction itself
/// (which submenu it's in) is the brighter/dimmer indicator, so individual
/// entries don't need their own arrow.
fn bias_direction_submenu(current: f64, direction: BiasDirection) -> SubMenu<NitwitTray> {
    // Snapped to the fine grid up front, and every generated value clamped
    // again below: without both, float drift from the subtraction/division
    // chain can otherwise print a value a hair past BIAS_MIN/BIAS_MAX (e.g.
    // "1.51" when BIAS_MAX is 1.5).
    let near_lo = (((current - BIAS_NEAR_SPAN).max(BIAS_MIN)) / BIAS_FINE_STEP).round()
        * BIAS_FINE_STEP;
    let near_hi = (((current + BIAS_NEAR_SPAN).min(BIAS_MAX)) / BIAS_FINE_STEP).round()
        * BIAS_FINE_STEP;
    const EPS: f64 = 1e-9;

    let coarse_steps = ((BIAS_MAX - BIAS_MIN) / BIAS_COARSE_STEP).round() as i64;
    let coarse_grid: Vec<f64> = (0..=coarse_steps)
        .map(|k| BIAS_MIN + k as f64 * BIAS_COARSE_STEP)
        .map(|v| (v / BIAS_FINE_STEP).round() * BIAS_FINE_STEP)
        .collect();

    let near_steps = ((near_hi - near_lo) / BIAS_FINE_STEP).round() as i64;
    let near: Vec<f64> = (0..=near_steps)
        .map(|k| (near_lo + k as f64 * BIAS_FINE_STEP).clamp(BIAS_MIN, BIAS_MAX))
        .collect();

    let (label, near_side, far): (&str, Vec<f64>, Vec<f64>) = match direction {
        BiasDirection::Dimmer => (
            "▼ Dimmer",
            near.iter().copied().filter(|&v| v < current - EPS).collect(),
            coarse_grid
                .iter()
                .copied()
                .filter(|&v| v < near_lo - EPS)
                .collect(),
        ),
        BiasDirection::Brighter => (
            "▲ Brighter",
            near.iter().copied().filter(|&v| v > current + EPS).collect(),
            coarse_grid
                .iter()
                .copied()
                .filter(|&v| v > near_hi + EPS)
                .collect(),
        ),
    };

    // Always ascending numeric order top-to-bottom: for Dimmer that's the
    // far (lower) values before the near cluster; for Brighter it's the
    // reverse, since the far values there are the higher ones.
    let (first, second) = match direction {
        BiasDirection::Dimmer => (far, near_side),
        BiasDirection::Brighter => (near_side, far),
    };
    let mut items: Vec<MenuItem<NitwitTray>> = first.iter().map(|&v| bias_item(v)).collect();
    if !first.is_empty() && !second.is_empty() {
        items.push(MenuItem::Separator);
    }
    items.extend(second.iter().map(|&v| bias_item(v)));

    SubMenu {
        label: label.into(),
        submenu: items,
        ..Default::default()
    }
}

/// Opens (or focuses) the app window — used for both a left-click on the
/// tray icon and the "Open Nitwit" menu item. Looks for it next to this
/// binary rather than assuming it's on `$PATH` — works whether both are
/// installed together in `~/.local/bin` or just built side by side in
/// `target/debug`. Always
/// spawns unconditionally: if an instance is already running (even
/// hidden), its own single-instance check notices, asks it to show itself,
/// and this new process exits immediately — there's never a second window.
fn open_app_window() {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("nitwit-tray: couldn't locate own executable: {e:#}");
            return;
        }
    };
    let Some(dir) = exe.parent() else {
        eprintln!("nitwit-tray: executable path has no parent directory");
        return;
    };
    match std::process::Command::new(dir.join("nitwit-app-window")).spawn() {
        Ok(mut child) => {
            // Dropping a `Child` doesn't reap it — without this, every
            // redundant launch (the tray's own single-instance handoff: a
            // click while the window is already open just asks it to show
            // itself and exits right away) would leave a permanent zombie
            // behind for as long as the tray keeps running, since nothing
            // else ever calls `wait` on it. A short-lived thread per spawn
            // is simplest here; these launches are rare (user clicks), not
            // a hot path worth pooling.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("nitwit-tray: failed to launch app window: {e:#}"),
    }
}

fn main() -> anyhow::Result<()> {
    let config = Config::load()?;
    let tray = NitwitTray { config };
    let service = ksni::TrayService::new(tray);
    let handle = service.handle();
    service.spawn();

    // React to external config changes (e.g. the app window editing a slider)
    // by refreshing the tray's own copy and icon.
    let _watcher = Config::watch(move |new_cfg| {
        handle.update(|tray: &mut NitwitTray| tray.config = new_cfg);
    })?;

    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
