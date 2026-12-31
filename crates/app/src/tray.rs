//! System tray icon, via the `StatusNotifierItem` D-Bus protocol (no Qt/GTK
//! dependency). Toggling "Enabled" just writes the shared config file; the
//! daemon picks the change up on its own via its file watcher.
//!
//! Runs on its own thread (`ksni::TrayService::spawn`), separate from the
//! gpui-kit window's event loop on the main thread. "Open Nitwit" and a left
//! click both just push onto `show_tx` — see `main.rs` for how the gpui side
//! polls that channel to open/raise the window in-process.

use std::sync::mpsc::Sender;

use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
use ksni::{Icon, MenuItem, ToolTip, Tray};
use nitwit_common::Config;

use crate::modifiers::{self, Modifiers};

/// Bias range for the right-click "Bias" submenu — matches the app window's
/// bias slider (0.2..=1.8, 1.0 = the curve as drawn).
const BIAS_MIN: f64 = 0.2;
const BIAS_MAX: f64 = 1.8;
/// Coarse step for the "jump far" values at both ends of the range.
const BIAS_COARSE_STEP: f64 = 0.1;
/// Fine step for the handful of values clustered close to the current bias.
const BIAS_FINE_STEP: f64 = 0.02;
/// How far on either side of the current bias the fine-step cluster reaches.
const BIAS_NEAR_SPAN: f64 = 0.1;
/// What one wheel notch over the icon moves the minimum or maximum by.
const BRIGHTNESS_STEP: f64 = 0.01;
/// What one wheel notch over the icon moves the bias by.
const BIAS_SCROLL_STEP: f64 = 0.01;
/// The scroll delta of one wheel notch; touchpads send fractions of it.
const NOTCH: i32 = 120;
/// Readable on both light and dark tooltips.
const LEGEND_COLOR: &str = "#888888";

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

pub struct NitwitTray {
    pub config: Config,
    pub show_tx: Sender<()>,
    /// The modifiers last seen held, which pick what the tooltip lights up.
    pub held: Modifiers,
    /// Scroll delta received that hasn't added up to a whole notch yet.
    pub scroll_remainder: i32,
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
        // Plasma cuts the description off after 8 lines.
        let description = if self.config.enabled {
            // What a scroll would change now is bold, and its line of the
            // legend keeps the tooltip's own text color.
            let target = scroll_target(self.held);
            let value = |of: ScrollTarget, text: String| {
                if target == Some(of) {
                    format!("<b>{text}</b>")
                } else {
                    text
                }
            };
            let legend = [
                (ScrollTarget::Bias, "Scroll: Bias"),
                (ScrollTarget::Max, "Ctrl + Scroll: Max brightness"),
                (ScrollTarget::Min, "Alt + Scroll: Min brightness"),
            ]
            .map(|(of, line)| {
                if target == Some(of) {
                    line.to_string()
                } else {
                    format!("<font color='{LEGEND_COLOR}'>{line}</font>")
                }
            });
            let min = format!("{:.0}", self.config.min_brightness_frac * 100.0);
            let max = format!("{:.0}%", self.config.max_brightness_frac * 100.0);
            format!(
                "Enabled<br>Bias {}<br>Brightness range {}–{}<br><br>{}",
                value(ScrollTarget::Bias, format!("{:.2}", self.config.bias)),
                value(ScrollTarget::Min, min),
                value(ScrollTarget::Max, max),
                legend.join("<br>")
            )
        } else {
            "Disabled".into()
        };
        ToolTip {
            title: "Nitwit".into(),
            description,
            ..Default::default()
        }
    }

    fn scroll(&mut self, delta: i32, dir: &str) {
        if !self.config.enabled {
            return;
        }
        let held = modifiers::held();
        self.held = held;
        // Qt turns Alt+wheel into a horizontal scroll; any other horizontal
        // scroll is ignored.
        if dir.eq_ignore_ascii_case("horizontal") && !held.alt {
            return;
        }
        self.scroll_remainder += delta;
        let notches = self.scroll_remainder / NOTCH;
        self.scroll_remainder %= NOTCH;
        if notches == 0 {
            return;
        }
        let notches = f64::from(notches);
        let Some(target) = scroll_target(held) else {
            return;
        };
        let config = &mut self.config;
        if target == ScrollTarget::Max {
            let max = step_percent(config.max_brightness_frac, notches);
            config.max_brightness_frac = max.clamp(config.min_brightness_frac.min(1.0), 1.0);
        } else if target == ScrollTarget::Min {
            let min = step_percent(config.min_brightness_frac, notches);
            config.min_brightness_frac = min.clamp(0.0, config.max_brightness_frac.max(0.0));
        } else {
            let bias = config.bias + notches * BIAS_SCROLL_STEP;
            return set_bias(self, bias);
        }
        save(&self.config);
    }

    /// Primary activation — a single left click on most trays (confirmed
    /// against other tray apps on this system, not a double-click).
    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.show_tx.send(());
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let bias = self.config.bias;
        vec![
            StandardItem {
                label: "Open Nitwit".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.show_tx.send(());
                }),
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
                    save(&this.config);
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

/// What a wheel notch over the icon changes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScrollTarget {
    Bias,
    Max,
    Min,
}

/// `None` with Ctrl and Alt both held, which isn't one of the choices.
fn scroll_target(held: Modifiers) -> Option<ScrollTarget> {
    match (held.ctrl, held.alt) {
        (false, false) => Some(ScrollTarget::Bias),
        (true, false) => Some(ScrollTarget::Max),
        (false, true) => Some(ScrollTarget::Min),
        (true, true) => None,
    }
}

/// Sets `bias` to an absolute value, clamped and rounded to the scroll grid
/// (plain float arithmetic would otherwise drift, e.g. 0.30000000000000004).
fn set_bias(this: &mut NitwitTray, value: f64) {
    // Dividing by the inverse step leaves 0.94, not 0.9400000000000001.
    let per_unit = (1.0 / BIAS_SCROLL_STEP).round();
    let rounded = (value * per_unit).round() / per_unit;
    this.config.bias = rounded.clamp(BIAS_MIN, BIAS_MAX);
    save(&this.config);
}

fn save(config: &Config) {
    if let Err(e) = config.save() {
        eprintln!("nitwit-app: tray failed to save config: {e:#}");
    }
}

/// `frac` moved by `notches` brightness steps, kept on whole percents.
fn step_percent(frac: f64, notches: f64) -> f64 {
    ((frac + notches * BRIGHTNESS_STEP) * 100.0).round() / 100.0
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
