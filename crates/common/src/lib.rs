//! Shared config/paths used by the daemon, tray icon, and app window.
//!
//! Settings live in a plain KDE-style ini file, same format and location KDE
//! apps normally use (`~/.config/nitwitrc`), so the daemon can watch it and
//! react live when the tray or app window changes a value — no IPC needed, the
//! file *is* the shared state.

use std::path::PathBuf;

use anyhow::{Context, Result};
use ini::Ini;

pub mod captured_brightness_shm;
pub mod live_samples;
pub mod log;

/// A cubic Bézier from (0, 0), the maximum brightness, to (1, 1), the minimum,
/// given by its two control points. X is discomfort and Y is how far from the
/// maximum toward the minimum to dim, both 0..=1; within those limits more
/// discomfort never brightens the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Curve {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
}

impl Curve {
    /// The straight line, with its control points spread along it.
    pub const STRAIGHT: Self = Self { x1: 0.33, y1: 0.33, x2: 0.67, y2: 0.67 };

    /// The control points as whole percents, the form readings record.
    pub fn percents(self) -> [u8; 4] {
        [self.x1, self.y1, self.x2, self.y2].map(|v| (v.clamp(0.0, 1.0) * 100.0).round() as u8)
    }

    pub fn from_percents(p: [u8; 4]) -> Self {
        let [x1, y1, x2, y2] = p.map(|v| f64::from(v) / 100.0);
        Self { x1, y1, x2, y2 }
    }
}

/// All the user-tunable knobs, plus the fixed timing constants that aren't
/// meant to be user-facing (yet) but live here so every binary agrees on them.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Master on/off switch for the whole auto-dim behavior.
    pub enabled: bool,
    /// Never auto-dim below this fraction of max panel brightness.
    pub min_brightness_frac: f64,
    /// Never auto-dim above this fraction (normally 1.0).
    pub max_brightness_frac: f64,
    /// Bends the whole drawn curve (0.2..=1.8): 1.0 leaves it as drawn, lower
    /// dims sooner, higher holds brighter longer. Neither end of the range
    /// moves.
    pub bias: f64,
    /// The dimming curve as drawn, from the maximum to the minimum.
    pub curve: Curve,
    /// Smoothing factor per sample, toward the new target (0..1, higher = snappier).
    pub ema_alpha: f64,
    pub ac_interval_ms: u64,
    pub battery_interval_normal_ms: u64,
    pub battery_interval_low_ms: u64,
    pub battery_low_pct: f64,
    pub low_battery_sleep_pct: f64,
    pub resume_pct: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            min_brightness_frac: 0.15,
            max_brightness_frac: 1.0,
            bias: 1.0,
            curve: Curve::STRAIGHT,
            ema_alpha: 0.3,
            ac_interval_ms: 5_000,
            battery_interval_normal_ms: 20_000,
            battery_interval_low_ms: 45_000,
            battery_low_pct: 50.0,
            low_battery_sleep_pct: 20.0,
            resume_pct: 30.0,
        }
    }
}

const SECTION: &str = "General";

impl Config {
    /// Every setting as `(config-file key, value as text)`, in file order.
    pub fn settings(&self) -> Vec<(&'static str, String)> {
        vec![
            ("enabled", self.enabled.to_string()),
            ("min_brightness_frac", self.min_brightness_frac.to_string()),
            ("max_brightness_frac", self.max_brightness_frac.to_string()),
            ("bias", self.bias.to_string()),
            ("curve_x1", self.curve.x1.to_string()),
            ("curve_y1", self.curve.y1.to_string()),
            ("curve_x2", self.curve.x2.to_string()),
            ("curve_y2", self.curve.y2.to_string()),
            ("ema_alpha", self.ema_alpha.to_string()),
            ("ac_interval_ms", self.ac_interval_ms.to_string()),
            (
                "battery_interval_normal_ms",
                self.battery_interval_normal_ms.to_string(),
            ),
            (
                "battery_interval_low_ms",
                self.battery_interval_low_ms.to_string(),
            ),
            ("battery_low_pct", self.battery_low_pct.to_string()),
            (
                "low_battery_sleep_pct",
                self.low_battery_sleep_pct.to_string(),
            ),
            ("resume_pct", self.resume_pct.to_string()),
        ]
    }

    /// The settings that differ from `old`, as `(key, old value, new value)`.
    /// Each of the curve's handles is one setting here, though the file keeps
    /// its two coordinates apart.
    pub fn changes_from(&self, old: &Config) -> Vec<(&'static str, String, String)> {
        let shown = |config: &Config| {
            let handle = |x: f64, y: f64| format!("({x:.2}, {y:.2})");
            let Curve { x1, y1, x2, y2 } = config.curve;
            let mut settings = config.settings();
            settings.retain(|(key, _)| !key.starts_with("curve_"));
            settings.push(("bright_handle", handle(x1, y1)));
            settings.push(("dark_handle", handle(x2, y2)));
            settings
        };
        shown(old)
            .into_iter()
            .zip(shown(self))
            .filter(|((_, a), (_, b))| a != b)
            .map(|((key, a), (_, b))| (key, a, b))
            .collect()
    }

    /// `~/.config/nitwitrc`, matching KDE's own config-file convention.
    pub fn path() -> Result<PathBuf> {
        let dir = dirs::config_dir().context("no config dir (HOME/XDG_CONFIG_HOME unset)")?;
        Ok(dir.join("nitwitrc"))
    }

    /// Loads the config file if present; falls back to defaults for any key
    /// that's missing or fails to parse, rather than refusing to start.
    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        let defaults = Self::default();
        let Ok(ini) = Ini::load_from_file(&path) else {
            return Ok(defaults);
        };
        let section = ini.section(Some(SECTION));
        let get = |key: &str, fallback: f64| -> f64 {
            section
                .and_then(|s| s.get(key))
                .and_then(|v| v.parse().ok())
                .unwrap_or(fallback)
        };
        let get_u64 = |key: &str, fallback: u64| -> u64 {
            section
                .and_then(|s| s.get(key))
                .and_then(|v| v.parse().ok())
                .unwrap_or(fallback)
        };
        let get_bool = |key: &str, fallback: bool| -> bool {
            section
                .and_then(|s| s.get(key))
                .and_then(|v| v.parse().ok())
                .unwrap_or(fallback)
        };
        Ok(Self {
            enabled: get_bool("enabled", defaults.enabled),
            min_brightness_frac: get("min_brightness_frac", defaults.min_brightness_frac),
            max_brightness_frac: get("max_brightness_frac", defaults.max_brightness_frac),
            bias: get("bias", defaults.bias),
            curve: Curve {
                x1: get("curve_x1", defaults.curve.x1),
                y1: get("curve_y1", defaults.curve.y1),
                x2: get("curve_x2", defaults.curve.x2),
                y2: get("curve_y2", defaults.curve.y2),
            },
            ema_alpha: get("ema_alpha", defaults.ema_alpha),
            ac_interval_ms: get_u64("ac_interval_ms", defaults.ac_interval_ms),
            battery_interval_normal_ms: get_u64(
                "battery_interval_normal_ms",
                defaults.battery_interval_normal_ms,
            ),
            battery_interval_low_ms: get_u64(
                "battery_interval_low_ms",
                defaults.battery_interval_low_ms,
            ),
            battery_low_pct: get("battery_low_pct", defaults.battery_low_pct),
            low_battery_sleep_pct: get("low_battery_sleep_pct", defaults.low_battery_sleep_pct),
            resume_pct: get("resume_pct", defaults.resume_pct),
        })
    }

    /// True if the config file parses and has its `[General]` section, i.e.
    /// isn't caught empty mid-rewrite.
    fn file_is_complete() -> bool {
        let Ok(path) = Self::path() else {
            return false;
        };
        Ini::load_from_file(&path)
            .ok()
            .is_some_and(|ini| ini.section(Some(SECTION)).is_some())
    }

    /// Writes the config back out, e.g. after the tray or app window changes a
    /// slider. The daemon picks this up via `watch` rather than polling.
    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut ini = Ini::new();
        ini.with_section(Some(SECTION))
            .set("enabled", self.enabled.to_string())
            .set("min_brightness_frac", self.min_brightness_frac.to_string())
            .set("max_brightness_frac", self.max_brightness_frac.to_string())
            .set("bias", self.bias.to_string())
            .set("curve_x1", self.curve.x1.to_string())
            .set("curve_y1", self.curve.y1.to_string())
            .set("curve_x2", self.curve.x2.to_string())
            .set("curve_y2", self.curve.y2.to_string())
            .set("ema_alpha", self.ema_alpha.to_string())
            .set("ac_interval_ms", self.ac_interval_ms.to_string())
            .set(
                "battery_interval_normal_ms",
                self.battery_interval_normal_ms.to_string(),
            )
            .set(
                "battery_interval_low_ms",
                self.battery_interval_low_ms.to_string(),
            )
            .set("battery_low_pct", self.battery_low_pct.to_string())
            .set(
                "low_battery_sleep_pct",
                self.low_battery_sleep_pct.to_string(),
            )
            .set("resume_pct", self.resume_pct.to_string());
        ini.write_to_file(&path)
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Watches the config file for changes (e.g. the tray or app window calling
    /// `save`) and invokes `on_change` with the freshly reloaded config each
    /// time. Runs the watcher on its own thread; drop the returned guard to
    /// stop it.
    pub fn watch(mut on_change: impl FnMut(Config) + Send + 'static) -> Result<ConfigWatcher> {
        use notify::{RecursiveMode, Watcher};

        let path = Self::path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if !path.exists() {
            Self::default().save()?;
        }

        let (tx, rx) = std::sync::mpsc::channel();
        // The folder is watched, not the file: many editors save by putting a
        // new file in its place, which would end a watch on the old one.
        let name = path.file_name().map(|n| n.to_owned());
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            // Reading the file is an event too, and must not count.
            let relevant = event.as_ref().is_ok_and(|e| {
                !e.kind.is_access() && e.paths.iter().any(|p| p.file_name() == name.as_deref())
            });
            if relevant {
                let _ = tx.send(());
            }
        })?;
        let folder = path.parent().context("the config file has no folder")?;
        watcher.watch(folder, RecursiveMode::NonRecursive)?;

        let handle = std::thread::spawn(move || {
            while rx.recv().is_ok() {
                // `save` truncates and rewrites the file, so one save is
                // several events, and the first can arrive while the file is
                // empty. Let the burst settle, and skip a file that is still
                // empty rather than load it as all defaults
                // (which would briefly reset every setting).
                while rx.recv_timeout(std::time::Duration::from_millis(60)).is_ok() {}
                if !Self::file_is_complete() {
                    continue;
                }
                if let Ok(cfg) = Config::load() {
                    on_change(cfg);
                }
            }
        });

        Ok(ConfigWatcher {
            _watcher: watcher,
            _handle: handle,
        })
    }
}

/// Keeps the config file watcher (and its background thread) alive. Drop to
/// stop watching.
pub struct ConfigWatcher {
    _watcher: notify::RecommendedWatcher,
    _handle: std::thread::JoinHandle<()>,
}

/// A cubic Bézier coordinate at parameter `t`, from 0 to 1 through controls
/// `a` and `b`.
fn bezier(a: f64, b: f64, t: f64) -> f64 {
    let rest = 1.0 - t;
    3.0 * rest * rest * t * a + 3.0 * rest * t * t * b + t * t * t
}

/// How far toward the minimum (0..=1) the drawn curve dims at a discomfort
/// (0..=1).
pub fn dimming_curve(discomfort: f64, curve: Curve) -> f64 {
    let [x1, y1, x2, y2] = [curve.x1, curve.y1, curve.x2, curve.y2].map(|v| v.clamp(0.0, 1.0));
    // X never decreases along the curve, so bisect for the parameter.
    let (mut low, mut high) = (0.0_f64, 1.0_f64);
    for _ in 0..50 {
        let mid = (low + high) / 2.0;
        if bezier(x1, x2, mid) < discomfort {
            low = mid;
        } else {
            high = mid;
        }
    }
    bezier(y1, y2, (low + high) / 2.0)
}

/// The drawn curve's dimming bent by the bias, keeping 0 and 1 where they are.
/// Biases the same distance either side of 1.0 bend by mirror-image amounts.
fn apply_bias(dim: f64, bias: f64) -> f64 {
    let bias = bias.clamp(0.2, 1.8);
    let weight = if bias <= 1.0 { bias } else { 1.0 / (2.0 - bias) };
    dim / (dim + weight * (1.0 - dim))
}

/// The dimming in effect: the drawn curve with the bias on top.
pub fn dimming(discomfort: f64, curve: Curve, bias: f64) -> f64 {
    apply_bias(dimming_curve(discomfort, curve), bias)
}

/// How uncomfortable the screen is (0..=1): bright content in a dark room.
pub fn discomfort(ambient_luma: f64, content_luma: f64) -> f64 {
    let ambient_norm = (ambient_luma / 255.0).clamp(0.0, 1.0);
    let content_norm = (content_luma / 255.0).clamp(0.0, 1.0);
    content_norm * (1.0 - ambient_norm)
}

/// Dark room + bright/white content => dim, along the configured curve from
/// the maximum down to the minimum.
/// Bright room, or dark content, stays near full brightness.
pub fn target_fraction(ambient_luma: f64, content_luma: f64, cfg: &Config) -> f64 {
    // `f64::clamp` panics if min > max — and the config's min/max sliders
    // can be dragged independently, so a user can (and, while testing this,
    // did) set min above max. Sort them here rather than trust the config.
    let (min_frac, max_frac) = if cfg.min_brightness_frac <= cfg.max_brightness_frac {
        (cfg.min_brightness_frac, cfg.max_brightness_frac)
    } else {
        (cfg.max_brightness_frac, cfg.min_brightness_frac)
    };
    let dim = dimming(discomfort(ambient_luma, content_luma), cfg.curve, cfg.bias);
    (max_frac - dim * (max_frac - min_frac)).clamp(min_frac, max_frac)
}

/// One stage of a brightness-averaging pyramid (webcam or screen), as a
/// single-channel grayscale image — for the app window's captured-brightness
/// display, not for any brightness computation itself.
#[derive(Debug, Clone)]
pub struct GrayThumb {
    pub width: u32,
    pub height: u32,
    /// Row-major, one byte per pixel.
    pub pixels: Vec<u8>,
}

/// Picks 5 level indices out of `0..levels` to show as captured-brightness
/// thumbnails — used by both the screen's GPU mip chain and the webcam's CPU
/// pyramid, so the two rows of thumbnails line up on comparable detail levels.
///
/// Plain even spacing (`i * (levels - 1) / 4`) puts the 2nd thumbnail too
/// close in resolution to the 1st to look meaningfully different. Instead:
/// the 1st and 5th stay at the very first and very last level; the 2nd jumps
/// to where plain even spacing would have put the *3rd* (skipping the
/// unhelpfully-similar one); the 4th stays at plain even spacing's 4th; and
/// the 3rd fills the resulting gap, at the midpoint between the (new) 2nd
/// and 4th.
pub fn pick_captured_brightness_levels(levels: u32) -> Vec<u32> {
    const COUNT: u32 = 5;
    if levels <= COUNT {
        return (0..levels).collect();
    }
    let last = levels - 1;
    let even = |i: u32| i * last / (COUNT - 1); // the old plain even-spacing formula
    let (second, fourth) = (even(2), even(3));
    let third = (second + fourth + 1) / 2;
    vec![0, second, third, fourth, last]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curves() -> impl Iterator<Item = Curve> {
        let steps = [0.0, 0.25, 0.5, 0.75, 1.0];
        (0..625).map(move |i: usize| Curve {
            x1: steps[i % 5],
            y1: steps[i / 5 % 5],
            x2: steps[i / 25 % 5],
            y2: steps[i / 125],
        })
    }

    #[test]
    fn the_default_curve_is_a_straight_line() {
        for i in 0..=10 {
            let d = f64::from(i) / 10.0;
            assert!((dimming(d, Curve::STRAIGHT, 1.0) - d).abs() < 1e-9);
        }
    }

    #[test]
    fn every_curve_keeps_its_ends_and_never_brightens_with_discomfort() {
        for curve in curves() {
            for bias in [0.2, 0.8, 1.0, 1.25, 1.8] {
                assert!(dimming(0.0, curve, bias).abs() < 1e-4, "{curve:?}");
                assert!((dimming(1.0, curve, bias) - 1.0).abs() < 1e-4, "{curve:?}");
                let mut last = 0.0;
                for i in 0..=100 {
                    let f = dimming(f64::from(i) / 100.0, curve, bias);
                    assert!(f >= last - 1e-9, "{curve:?}, bias {bias}");
                    last = f;
                }
            }
        }
    }

    #[test]
    fn a_low_bias_dims_sooner_without_lowering_the_maximum() {
        let cfg = Config { min_brightness_frac: 0.35, bias: 0.8, ..Config::default() };
        assert!((target_fraction(0.0, 0.0, &cfg) - 1.0).abs() < 1e-9);
        assert!((target_fraction(0.0, 255.0, &cfg) - 0.35).abs() < 1e-9);
        let unbiased = Config { bias: 1.0, ..cfg.clone() };
        assert!(target_fraction(0.0, 128.0, &cfg) < target_fraction(0.0, 128.0, &unbiased));
    }

    #[test]
    fn curves_survive_being_recorded_as_percents() {
        for curve in curves() {
            assert_eq!(Curve::from_percents(curve.percents()), curve);
        }
    }
}
