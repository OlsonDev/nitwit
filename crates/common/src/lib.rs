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
    /// Overall bias: 1.0 = normal, lower = generally dimmer, higher = generally
    /// brighter, for a temporary "I want it dimmer for a while" override.
    pub bias: f64,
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
    pub fn changes_from(&self, old: &Config) -> Vec<(&'static str, String, String)> {
        old.settings()
            .into_iter()
            .zip(self.settings())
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

/// Dark room + bright/white content => dim, biased and clamped per config.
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
    let ambient_norm = (ambient_luma / 255.0).clamp(0.0, 1.0);
    let content_norm = (content_luma / 255.0).clamp(0.0, 1.0);
    let discomfort = content_norm * (1.0 - ambient_norm);
    let base = max_frac - discomfort * (max_frac - min_frac);
    (base * cfg.bias).clamp(min_frac, max_frac)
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
