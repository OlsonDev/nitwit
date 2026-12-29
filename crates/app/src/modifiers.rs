//! Which modifier keys are down, for the tray's Ctrl+scroll and Alt+scroll.
//! `StatusNotifierItem`'s `Scroll` carries only a delta and an orientation,
//! and a Wayland client sees the keyboard only while it has focus, so this
//! asks XWayland. Plasma forwards modifier keys there while a Wayland window
//! is focused, unless its "legacy X11 apps" keyboard access is turned off —
//! then, or without an X server, no modifier reads as held.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;

const CONTROL_KEYSYMS: [u32; 2] = [0xffe3, 0xffe4]; // Control_L, Control_R
const ALT_KEYSYMS: [u32; 2] = [0xffe9, 0xffea]; // Alt_L, Alt_R

#[derive(Debug, Clone, Copy, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
}

pub fn held() -> Modifiers {
    query().unwrap_or_default()
}

fn query() -> Option<Modifiers> {
    let (conn, _) = x11rb::connect(None).ok()?;
    let first = conn.setup().min_keycode;
    let count = conn.setup().max_keycode - first + 1;
    let mapping = conn.get_keyboard_mapping(first, count).ok()?.reply().ok()?;
    let down = conn.query_keymap().ok()?.reply().ok()?.keys;
    let mut held = Modifiers::default();
    let per_key = usize::from(mapping.keysyms_per_keycode).max(1);
    for (keycode, keysyms) in (usize::from(first)..).zip(mapping.keysyms.chunks(per_key)) {
        if down[keycode / 8] & (1 << (keycode % 8)) != 0 {
            held.ctrl |= keysyms.iter().any(|k| CONTROL_KEYSYMS.contains(k));
            held.alt |= keysyms.iter().any(|k| ALT_KEYSYMS.contains(k));
        }
    }
    Some(held)
}
