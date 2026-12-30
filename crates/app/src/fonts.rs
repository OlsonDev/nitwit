//! Which font families the window is drawn in.
//!
//! On Linux GPUI asks the desktop for nothing: its UI font is the first
//! installed family of a list it carries, and its monospace font is one fixed
//! name. So the families are looked up here and named on the theme, from the
//! desktop's own settings, from fontconfig's generic aliases, or as picked in
//! the theme picker. Only the family is followed, not the size.

use std::process::Command;

use futures::channel::mpsc;
use futures::StreamExt;
use gpui_kit::component::Theme;
use gpui_kit::*;
use zbus::zvariant::OwnedValue;

use crate::theme_prefs::{self, FontSource};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SETTINGS: &str = "org.freedesktop.portal.Settings";
const NAMESPACE: &str = "org.gnome.desktop.interface";
const UI_KEY: &str = "font-name";
const MONO_KEY: &str = "monospace-font-name";

/// An interface and a monospace family, where a source names them.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Families {
    pub ui: Option<SharedString>,
    pub mono: Option<SharedString>,
}

impl Families {
    /// These, with `other`'s wherever one is missing.
    fn or(&self, other: &Families) -> Families {
        Families {
            ui: self.ui.clone().or_else(|| other.ui.clone()),
            mono: self.mono.clone().or_else(|| other.mono.clone()),
        }
    }
}

struct Fonts {
    /// Every family the text system can draw, and the fixed-width ones.
    installed: Vec<SharedString>,
    monospace: Vec<SharedString>,
    /// What GPUI chose by itself, for when no source names anything.
    fallback: Families,
    desktop: Families,
    fontconfig: Families,
}

impl Global for Fonts {}

/// Looks the families up, applies the chosen source's, and keeps following the
/// desktop's. Call once, after the theme and its prefs are set up.
pub fn init(cx: &mut App) {
    let installed: Vec<SharedString> =
        cx.text_system().all_font_names().into_iter().map(SharedString::from).collect();
    let desktop = desktop(&installed);
    let fontconfig = fontconfig(&installed);
    let mut monospace: Vec<SharedString> = run("fc-list", &[":spacing=mono", "-f", "%{family[0]}\n"])
        .lines()
        // Bitmap cursor faces and symbol sets are fixed-width too.
        .filter(|name| !["Emoji", "Symbols", "SignWriting", ".pcf"].iter().any(|s| name.contains(s)))
        .filter_map(|name| installed.iter().find(|have| have.as_ref() == name).cloned())
        .chain(desktop.mono.clone())
        .chain(fontconfig.mono.clone())
        .collect();
    monospace.sort();
    monospace.dedup();
    let theme = Theme::global(cx);
    let fallback = Families {
        ui: Some(theme.font_family.clone()),
        mono: Some(theme.mono_font_family.clone()),
    };
    cx.set_global(Fonts { installed, monospace, fallback, desktop, fontconfig });
    apply(cx);
    follow_desktop(cx);
}

pub fn installed(cx: &App) -> Vec<SharedString> {
    cx.global::<Fonts>().installed.clone()
}

pub fn monospace(cx: &App) -> Vec<SharedString> {
    cx.global::<Fonts>().monospace.clone()
}

/// What `source` would draw with.
pub fn families(source: FontSource, cx: &App) -> Families {
    let fonts = cx.global::<Fonts>();
    let system = fonts.desktop.or(&fonts.fontconfig).or(&fonts.fallback);
    match source {
        FontSource::Desktop => system,
        FontSource::Fontconfig => fonts.fontconfig.or(&fonts.fallback),
        FontSource::Custom => {
            let prefs = theme_prefs::get(cx);
            // A font since uninstalled is passed over.
            let have = |name: Option<String>| {
                fonts.installed.iter().find(|f| name.as_deref() == Some(f.as_ref())).cloned()
            };
            Families { ui: have(prefs.font_ui), mono: have(prefs.font_mono) }.or(&system)
        }
    }
}

/// Puts the chosen source's families on the theme.
pub fn apply(cx: &mut App) {
    let families = families(theme_prefs::get(cx).font_source, cx);
    Theme::update(cx, |theme| {
        if let Some(ui) = families.ui {
            theme.font_family = ui;
        }
        if let Some(mono) = families.mono {
            theme.mono_font_family = mono;
        }
    });
    cx.refresh_windows();
}

fn run(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

fn fontconfig(installed: &[SharedString]) -> Families {
    let generic = |name: &str| {
        let family = run("fc-match", &["-f", "%{family[0]}", name]);
        installed.iter().find(|have| have.as_ref() == family).cloned()
    };
    Families { ui: generic("sans-serif"), mono: generic("monospace") }
}

fn portal() -> zbus::Result<zbus::blocking::Proxy<'static>> {
    let bus = zbus::blocking::Connection::session()?;
    zbus::blocking::Proxy::new(&bus, PORTAL, PORTAL_PATH, PORTAL_SETTINGS)
}

fn desktop(installed: &[SharedString]) -> Families {
    let Ok(portal) = portal() else {
        return Families::default();
    };
    let read = |key: &str| {
        let value: OwnedValue = portal.call("ReadOne", &(NAMESPACE, key)).ok()?;
        family_of(&String::try_from(value).ok()?, installed)
    };
    Families { ui: read(UI_KEY), mono: read(MONO_KEY) }
}

/// The installed family named by a description such as `Cantarell Bold 11`:
/// a family, perhaps some style words, and a size.
fn family_of(description: &str, installed: &[SharedString]) -> Option<SharedString> {
    let mut words: Vec<&str> = description.split_whitespace().collect();
    if words.last().is_some_and(|size| size.parse::<f32>().is_ok()) {
        words.pop();
    }
    while !words.is_empty() {
        let name = words.join(" ");
        let name = name.trim_end_matches(',');
        if let Some(family) = installed.iter().find(|have| have.as_ref() == name) {
            return Some(family.clone());
        }
        words.pop();
    }
    None
}

/// Applies the desktop's fonts again whenever they are changed.
fn follow_desktop(cx: &mut App) {
    let (changed_tx, mut changed_rx) = mpsc::unbounded();
    std::thread::spawn(move || {
        let Ok(signals) = portal().and_then(|p| p.receive_signal("SettingChanged")) else {
            return;
        };
        for signal in signals {
            let body = signal.body();
            let Ok((namespace, key, _)) = body.deserialize::<(String, String, OwnedValue)>() else {
                continue;
            };
            if namespace == NAMESPACE
                && (key == UI_KEY || key == MONO_KEY)
                && changed_tx.unbounded_send(()).is_err()
            {
                break;
            }
        }
    });
    cx.spawn(async move |cx| {
        while changed_rx.next().await.is_some() {
            cx.update(|cx| {
                let found = desktop(&cx.global::<Fonts>().installed);
                cx.global_mut::<Fonts>().desktop = found;
                apply(cx);
            });
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn finds_the_family_in_a_font_description() {
        let installed: Vec<SharedString> =
            ["Noto Sans", "Cantarell", "Fira Code", "Fira Code Light"].map(SharedString::from).into();
        let found = |d: &str| family_of(d, &installed).map(|f| f.to_string());
        assert_eq!(found("Noto Sans  10").as_deref(), Some("Noto Sans"));
        assert_eq!(found("Cantarell Bold 11").as_deref(), Some("Cantarell"));
        assert_eq!(found("Fira Code Light 10.5").as_deref(), Some("Fira Code Light"));
        assert_eq!(found("Missing Sans 10"), None);
    }
}
