//! System tray icon, via the `StatusNotifierItem` D-Bus protocol (no Qt/GTK
//! dependency). Toggling "Enabled" just writes the shared config file; the
//! daemon picks the change up on its own via its file watcher.

use ksni::menu::{CheckmarkItem, StandardItem};
use ksni::{Icon, MenuItem, Tray};
use nitwit_common::Config;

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
        if self.config.enabled {
            "video-display".into()
        } else {
            "video-display-off".into()
        }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        Vec::new()
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            CheckmarkItem {
                label: "Enabled".into(),
                checked: self.config.enabled,
                activate: Box::new(|this: &mut Self| {
                    this.config.enabled = !this.config.enabled;
                    if let Err(e) = this.config.save() {
                        eprintln!("nitwit-tray: failed to save config: {e:#}");
                    }
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|_: &mut Self| std::process::exit(0)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

fn main() -> anyhow::Result<()> {
    let config = Config::load()?;
    let tray = NitwitTray { config };
    let service = ksni::TrayService::new(tray);
    let handle = service.handle();
    service.spawn();

    // React to external config changes (e.g. the debug UI editing a slider)
    // by refreshing the tray's own copy and icon.
    let _watcher = Config::watch(move |new_cfg| {
        handle.update(|tray: &mut NitwitTray| tray.config = new_cfg);
    })?;

    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
