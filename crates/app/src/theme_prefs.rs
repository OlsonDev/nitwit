//! Persisted choices about the window itself: which theme is picked (System,
//! or a named preset), the picker's two override switches, and whether the
//! captured-brightness thumbnails are in color. Kept in its own small
//! `key=value` file next to the main config rather than in `Config`, which
//! belongs to the daemon.
//!
//! Writes are debounced: every change updates the in-memory copy at once,
//! but the file is only written once changes have stopped for
//! [`SAVE_DELAY`], so e.g. holding NumPad + to flick through themes costs
//! one write, not one per theme. (A change made in the last
//! [`SAVE_DELAY`] before the process exits is lost.)

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::*;

const SAVE_DELAY: Duration = Duration::from_millis(600);

/// Where the window's font families come from (see `fonts`).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum FontSource {
    #[default]
    Desktop,
    Fontconfig,
    Custom,
}

impl FontSource {
    fn key(self) -> &'static str {
        match self {
            FontSource::Desktop => "desktop",
            FontSource::Fontconfig => "fontconfig",
            FontSource::Custom => "custom",
        }
    }
}

#[derive(Clone, Default)]
pub struct ThemePrefs {
    /// The picked theme's name, or `None` for "System" (follow the desktop).
    pub theme: Option<String>,
    pub use_titlebar_bg: bool,
    pub match_switch_thumb_to_slider: bool,
    pub color_thumbnails: bool,
    pub font_source: FontSource,
    /// The families picked for [`FontSource::Custom`].
    pub font_ui: Option<String>,
    pub font_mono: Option<String>,
}

impl ThemePrefs {
    fn path() -> Option<PathBuf> {
        let main = nitwit_common::Config::path().ok()?;
        Some(main.parent()?.join("nitwit-app-window.conf"))
    }

    fn load() -> Self {
        let mut prefs = Self::default();
        let Some(text) = Self::path().and_then(|p| std::fs::read_to_string(p).ok()) else {
            return prefs;
        };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            match key {
                "theme" => prefs.theme = (!value.is_empty()).then(|| value.to_string()),
                "app_bg_titlebar" => prefs.use_titlebar_bg = value == "true",
                "switch_thumb_matches_slider" => {
                    prefs.match_switch_thumb_to_slider = value == "true"
                }
                "color_thumbnails" => prefs.color_thumbnails = value == "true",
                "font_source" => {
                    prefs.font_source = [FontSource::Fontconfig, FontSource::Custom]
                        .into_iter()
                        .find(|source| source.key() == value)
                        .unwrap_or_default()
                }
                "font_ui" => prefs.font_ui = (!value.is_empty()).then(|| value.to_string()),
                "font_mono" => prefs.font_mono = (!value.is_empty()).then(|| value.to_string()),
                _ => {}
            }
        }
        prefs
    }

    fn save(&self) {
        let Some(path) = Self::path() else {
            return;
        };
        let text = format!(
            "theme={}\napp_bg_titlebar={}\nswitch_thumb_matches_slider={}\ncolor_thumbnails={}\nfont_source={}\nfont_ui={}\nfont_mono={}\n",
            self.theme.as_deref().unwrap_or(""),
            self.use_titlebar_bg,
            self.match_switch_thumb_to_slider,
            self.color_thumbnails,
            self.font_source.key(),
            self.font_ui.as_deref().unwrap_or(""),
            self.font_mono.as_deref().unwrap_or(""),
        );
        if let Err(e) = std::fs::write(&path, text) {
            eprintln!("nitwit-app: failed to save {}: {e}", path.display());
        }
    }
}

struct Store {
    prefs: ThemePrefs,
    /// The pending debounced write; replacing it drops (cancels) the last.
    pending: Option<Task<()>>,
}

impl Global for Store {}

/// Loads the saved prefs into a global store and returns a copy.
pub fn init(cx: &mut App) -> ThemePrefs {
    let prefs = ThemePrefs::load();
    cx.set_global(Store { prefs: prefs.clone(), pending: None });
    prefs
}

pub fn get(cx: &App) -> ThemePrefs {
    cx.global::<Store>().prefs.clone()
}

/// Applies `edit` to the stored prefs and schedules the debounced write.
pub fn update(cx: &mut App, edit: impl FnOnce(&mut ThemePrefs)) {
    edit(&mut cx.global_mut::<Store>().prefs);
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(SAVE_DELAY).await;
        cx.update(|cx| cx.global::<Store>().prefs.save());
    });
    cx.global_mut::<Store>().pending = Some(task);
}
