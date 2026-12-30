pub mod capture;
pub mod captured_brightness_publish;
pub mod portal;
pub mod power;
pub mod service;
pub mod suspend;
pub mod webcam;

use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Wakes the main loop early. Raised while nobody is waiting, it ends the next
/// wait at once, so nothing is missed.
#[derive(Default)]
pub struct Signal {
    raised: Mutex<bool>,
    changed: Condvar,
}

impl Signal {
    pub fn raise(&self) {
        *self.raised.lock().unwrap() = true;
        self.changed.notify_one();
    }

    /// Returns when raised, or after `timeout`.
    pub fn wait(&self, timeout: Duration) {
        let raised = self.raised.lock().unwrap();
        let (mut raised, _) =
            self.changed.wait_timeout_while(raised, timeout, |raised| !*raised).unwrap();
        *raised = false;
    }
}

/// What one frame of a source provides for the captured-brightness display.
#[derive(Debug, Clone)]
pub struct Captured {
    /// The first thumbnail, in color if asked.
    pub finest: nitwit_common::Thumb,
    /// The gray mip levels shown as thumbnails, finest first.
    pub levels: Vec<nitwit_common::Thumb>,
    /// The large version shown while the first thumbnail is hovered.
    pub preview: Option<nitwit_common::Thumb>,
}
