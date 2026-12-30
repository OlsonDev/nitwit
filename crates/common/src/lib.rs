//! Shared config/paths used by the daemon, tray icon, and app window.
//!
//! Settings live in a plain KDE-style ini file, same format and location KDE
//! apps normally use (`~/.config/nitwitrc`), so the daemon can watch it and
//! react live when the tray or app window changes a value — no IPC needed, the
//! file *is* the shared state.

use std::path::PathBuf;

use anyhow::{Context, Result};
use ini::Ini;

pub mod stats;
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

/// How many levels higher the webcam reads by a white screen at full brightness
/// than by a black one: the screen's own light on whoever is in front of it.
/// Measured from about 2,300 changes on screen in one laptop's logs.
const SCREEN_GLOW: f64 = 16.0;
/// What a typical screen puts out, as a fraction of that. Readings are adjusted
/// relative to it, so that they stay as they were for an ordinary screen.
const TYPICAL_EMISSION: f64 = 0.15;

/// How much light the screen puts out, from 0 to 1, showing content of this
/// luma at this fraction of the panel's maximum.
pub fn emission(content_luma: f64, level: f64) -> f64 {
    content_luma / 255.0 * level
}

/// The webcam's reading with the screen's part taken out, leaving the room's.
pub fn room_luma(webcam_luma: f64, emission: f64) -> f64 {
    (webcam_luma - SCREEN_GLOW * (emission - TYPICAL_EMISSION)).clamp(0.0, 255.0)
}

/// A change in target smaller than this fraction of the panel is left alone,
/// so that sensor noise can't work the brightness up and down.
const DEADBAND: f64 = 0.01;

/// The brightness on its way to its target: down at once, so a bright screen
/// never gets to glare, and up gradually.
#[derive(Debug, Clone, Copy)]
pub struct Glide {
    /// A fraction of the panel maximum.
    pub level: f64,
    pub rising: bool,
}

impl Glide {
    pub fn new(level: f64) -> Self {
        Self { level, rising: false }
    }

    /// Moves toward `target`, `elapsed` seconds after the last step, with a
    /// rise taking about `over` seconds.
    pub fn advance(&mut self, target: f64, elapsed: f64, over: f64) {
        if target < self.level - DEADBAND || (self.rising && target <= self.level) {
            *self = Self::new(target);
        } else if self.rising {
            // Eases out, 95% of the way there after `over`.
            let step = if over > 0.0 { 1.0 - (-3.0 * elapsed / over).exp() } else { 1.0 };
            self.level += (target - self.level) * step;
            if target - self.level < 0.002 {
                *self = Self::new(target);
            }
        } else if target > self.level + DEADBAND {
            // Starts on the next step, so a long wait before it doesn't count.
            self.rising = true;
        }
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
    /// How long brightening takes, in milliseconds. Dimming is immediate.
    pub brighten_ms: u64,
    pub ac_interval_ms: u64,
    /// Whether the camera stays connected on battery, rather than being
    /// opened for each reading.
    pub webcam_keep_connected: bool,
    /// How often the webcam is read on battery, and when it runs low.
    pub battery_interval_normal_ms: u64,
    pub battery_interval_low_ms: u64,
    /// At or below this charge, on battery; 0 for never.
    pub battery_low_pct: f64,
    /// Everything stops at or below this charge, on battery; 0 for never.
    pub low_battery_sleep_pct: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            min_brightness_frac: 0.15,
            max_brightness_frac: 1.0,
            bias: 1.0,
            curve: Curve::STRAIGHT,
            brighten_ms: 1_000,
            ac_interval_ms: 5_000,
            webcam_keep_connected: false,
            battery_interval_normal_ms: 20_000,
            battery_interval_low_ms: 45_000,
            battery_low_pct: 50.0,
            low_battery_sleep_pct: 20.0,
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
            ("brighten_ms", self.brighten_ms.to_string()),
            ("ac_interval_ms", self.ac_interval_ms.to_string()),
            (
                "webcam_keep_connected",
                self.webcam_keep_connected.to_string(),
            ),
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
            brighten_ms: get_u64("brighten_ms", defaults.brighten_ms),
            ac_interval_ms: get_u64("ac_interval_ms", defaults.ac_interval_ms),
            webcam_keep_connected: get_bool("webcam_keep_connected", defaults.webcam_keep_connected),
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
            .set("brighten_ms", self.brighten_ms.to_string())
            .set("ac_interval_ms", self.ac_interval_ms.to_string())
            .set("webcam_keep_connected", self.webcam_keep_connected.to_string())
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
            );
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

/// One thumbnail of the captured-brightness display — not for any brightness
/// computation itself.
#[derive(Debug, Clone)]
pub struct Thumb {
    pub width: u32,
    pub height: u32,
    /// Full color, as BGRA, instead of one gray byte per pixel.
    pub color: bool,
    /// Row-major.
    pub pixels: Vec<u8>,
}

impl Thumb {
    pub fn bytes_per_pixel(color: bool) -> usize {
        if color { 4 } else { 1 }
    }
}

/// One of the two things brightness is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Webcam,
    Screen,
}

/// The largest `source`-shaped size within `max`, never larger than `source`.
pub fn fit_size(source: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let scale = (f64::from(max.0) / f64::from(source.0))
        .min(f64::from(max.1) / f64::from(source.1))
        .min(1.0);
    let side = |s: u32| ((f64::from(s) * scale).round() as u32).max(1);
    (side(source.0), side(source.1))
}

/// The size of mip level `level` of a `size` image.
pub fn mip_size(size: (u32, u32), level: u32) -> (u32, u32) {
    ((size.0 >> level).max(1), (size.1 >> level).max(1))
}

/// The widest mip level a blurry thumbnail is made from, which is the width
/// they are drawn at.
const TILE_MAX_WIDTH: u32 = 120;

/// The fewest rows worth showing before the 1×1 level.
const TILE_MIN_HEIGHT: u32 = 3;

/// The mip levels of a `source`-sized image that are shown as thumbnails,
/// finest first.
pub fn tile_levels(source: (u32, u32)) -> std::ops::Range<u32> {
    let first = (0..31).find(|&l| mip_size(source, l).0 <= TILE_MAX_WIDTH).unwrap_or(0);
    let end = (first..31).find(|&l| mip_size(source, l).1 < TILE_MIN_HEIGHT).unwrap_or(31);
    first..end
}

/// A row of at most `count` thumbnails: `finest`, then mip `levels` spread
/// evenly from the first to the last, then the 1×1 `single`. Every one after
/// `finest` is a level as it is, so a row is never longer than there are.
pub fn thumbnail_steps(finest: Thumb, levels: &[Thumb], single: Thumb, count: usize) -> Vec<Thumb> {
    let steps = count.saturating_sub(2).min(levels.len());
    let mut out = vec![finest];
    out.extend((0..steps).map(|i| {
        let span = levels.len() - 1;
        // Rounded to the nearest; a lone step takes the middle.
        let at = match steps {
            1 => span / 2,
            _ => (i * span + (steps - 1) / 2) / (steps - 1),
        };
        levels[at].clone()
    }));
    out.push(single);
    out.truncate(count);
    out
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
    fn thumbnails_are_mip_levels_as_they_are() {
        let sizes = |source| {
            tile_levels(source).map(|l| mip_size(source, l)).collect::<Vec<_>>()
        };
        let screen = sizes((3200, 2000));
        assert_eq!(screen, [(100, 62), (50, 31), (25, 15), (12, 7), (6, 3)]);
        assert_eq!(sizes((1920, 1080)), [(120, 67), (60, 33), (30, 16), (15, 8), (7, 4)]);
        let gray = |(width, height): (u32, u32)| Thumb {
            width,
            height,
            color: false,
            pixels: vec![7; (width * height) as usize],
        };
        let levels: Vec<_> = screen.iter().copied().map(gray).collect();
        let widths = |count| {
            let row = thumbnail_steps(gray((160, 100)), &levels, gray((1, 1)), count);
            row.iter().map(|t| t.width).collect::<Vec<_>>()
        };
        assert_eq!(widths(5), [160, 100, 25, 6, 1]);
        assert_eq!(widths(6), [160, 100, 50, 12, 6, 1]);
        assert_eq!(widths(7), [160, 100, 50, 25, 12, 6, 1]);
        assert_eq!(widths(32), widths(7));
    }

    #[test]
    fn curves_survive_being_recorded_as_percents() {
        for curve in curves() {
            assert_eq!(Curve::from_percents(curve.percents()), curve);
        }
    }

    #[test]
    fn brightness_drops_at_once_and_rises_gradually() {
        let mut glide = Glide::new(0.9);
        glide.advance(0.4, 5.0, 1.0);
        assert_eq!((glide.level, glide.rising), (0.4, false));
        // Noise either way is ignored.
        for target in [0.405, 0.395] {
            glide.advance(target, 0.1, 1.0);
            assert_eq!(glide.level, 0.4);
        }
        glide.advance(0.9, 5.0, 1.0);
        assert_eq!((glide.level, glide.rising), (0.4, true));
        let mut levels = vec![];
        for _ in 0..200 {
            glide.advance(0.9, 0.016, 1.0);
            levels.push(glide.level);
        }
        assert!(levels.windows(2).all(|w| w[1] >= w[0]));
        assert!(levels[30] < 0.85 && levels[62] > 0.86, "{} {}", levels[30], levels[62]);
        assert_eq!((glide.level, glide.rising), (0.9, false));
    }

    #[test]
    fn a_rise_is_cut_short_by_a_drop() {
        let mut glide = Glide::new(0.3);
        glide.advance(0.9, 0.0, 1.0);
        glide.advance(0.9, 0.1, 1.0);
        glide.advance(0.2, 0.016, 1.0);
        assert_eq!((glide.level, glide.rising), (0.2, false));
    }

    #[test]
    fn the_screens_own_light_is_taken_out_of_the_reading() {
        // The same room, seen by a black screen and by a white one.
        let dark = room_luma(90.0, emission(0.0, 1.0));
        let lit = room_luma(106.0, emission(255.0, 1.0));
        assert_eq!(dark, lit);
        // An ordinary screen leaves the reading alone.
        assert_eq!(room_luma(90.0, TYPICAL_EMISSION), 90.0);
    }
}
