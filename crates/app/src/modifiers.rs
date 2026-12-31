//! Which modifier keys are down, for the tray's Ctrl+scroll and Alt+scroll and
//! for the tooltip that says which of them applies. `StatusNotifierItem`'s
//! `Scroll` carries only a delta and an orientation, and a Wayland client sees
//! the keyboard only while it has focus, so this asks XWayland. Plasma forwards
//! modifier keys there while a Wayland window is focused, unless its "legacy
//! X11 apps" keyboard access is turned off — then, or without an X server, no
//! modifier reads as held.

use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const CONTROL_KEYSYMS: [u32; 2] = [0xffe3, 0xffe4]; // Control_L, Control_R
const ALT_KEYSYMS: [u32; 2] = [0xffe9, 0xffea]; // Alt_L, Alt_R

/// How often [`watch`] looks, short enough that the tooltip keeps up with a
/// finger.
const WATCH_EVERY: Duration = Duration::from_millis(100);
/// How long [`watch`] waits for an X server that isn't there.
const RECONNECT_AFTER: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
}

pub fn held() -> Modifiers {
    Keyboard::open().and_then(|keyboard| keyboard.held()).unwrap_or_default()
}

/// Calls `changed` from its own thread whenever a modifier goes down or up.
pub fn watch(changed: impl Fn(Modifiers) + Send + 'static) {
    std::thread::spawn(move || {
        let mut last = Modifiers::default();
        let mut report = |now: Modifiers| {
            if now != last {
                last = now;
                changed(now);
            }
        };
        loop {
            let Some(keyboard) = Keyboard::open() else {
                report(Modifiers::default());
                std::thread::sleep(RECONNECT_AFTER);
                continue;
            };
            while let Some(now) = keyboard.held() {
                report(now);
                std::thread::sleep(WATCH_EVERY);
                if keyboard.remapped() {
                    break;
                }
            }
        }
    });
}

/// A connection to the X server, and the keys that were its modifiers when it
/// was made.
struct Keyboard {
    conn: RustConnection,
    ctrl: Vec<u8>,
    alt: Vec<u8>,
}

impl Keyboard {
    fn open() -> Option<Self> {
        let (conn, _) = x11rb::connect(None).ok()?;
        let first = conn.setup().min_keycode;
        let count = conn.setup().max_keycode - first + 1;
        let mapping = conn.get_keyboard_mapping(first, count).ok()?.reply().ok()?;
        let per_key = usize::from(mapping.keysyms_per_keycode).max(1);
        let keys_for = |wanted: [u32; 2]| {
            (first..=u8::MAX)
                .zip(mapping.keysyms.chunks(per_key))
                .filter(|(_, keysyms)| keysyms.iter().any(|k| wanted.contains(k)))
                .map(|(keycode, _)| keycode)
                .collect()
        };
        let (ctrl, alt) = (keys_for(CONTROL_KEYSYMS), keys_for(ALT_KEYSYMS));
        Some(Self { conn, ctrl, alt })
    }

    /// `None` once the X server is gone.
    fn held(&self) -> Option<Modifiers> {
        let down = self.conn.query_keymap().ok()?.reply().ok()?.keys;
        let any = |keys: &[u8]| {
            keys.iter()
                .any(|&k| down[usize::from(k / 8)] & (1 << (k % 8)) != 0)
        };
        Some(Modifiers { ctrl: any(&self.ctrl), alt: any(&self.alt) })
    }

    /// Whether the keyboard layout changed, moving the keys to look at. Also
    /// drains the events an X connection would otherwise pile up.
    fn remapped(&self) -> bool {
        let mut remapped = false;
        while let Ok(Some(event)) = self.conn.poll_for_event() {
            remapped |= matches!(event, Event::MappingNotify(_));
        }
        remapped
    }
}
