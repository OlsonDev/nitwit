//! Publishes a live captured-brightness snapshot (both brightness sources'
//! value + their mip-chain thumbnails) into shared memory for the app window
//! to read, and watches that same shared memory for a "someone's actually
//! watching" flag set by the app window — only paying for the extra
//! webcam/GPU work while that flag is set.

use std::sync::Arc;
use std::time::Duration;

use nitwit_common::captured_brightness_shm::CapturedBrightnessShm;

use crate::capture::LiveScreenCapture;
use crate::webcam::AmbientFeed;

const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Spawns the publisher thread. Non-fatal to the daemon's core job if the
/// shared-memory file can't be opened — this is optional tooling, not a
/// reason to refuse to start.
pub fn spawn(capture: Arc<LiveScreenCapture>, ambient: Arc<AmbientFeed>) {
    std::thread::Builder::new()
        .name("nitwit-captured-brightness-publish".into())
        .spawn(move || {
            let shm = match CapturedBrightnessShm::open() {
                Ok(shm) => shm,
                Err(e) => {
                    nitwit_common::log::error(
                        "app link",
                        format!("shared memory unavailable, app window won't see live data: {e:#}"),
                    );
                    return;
                }
            };

            loop {
                let requested = shm.captured_brightness_requested();
                capture.set_captured_brightness_enabled(requested);
                ambient.set_captured_brightness_enabled(requested);

                shm.write_snapshot(
                    ambient.luma(),
                    &ambient.thumbnails(),
                    capture.content_luma(),
                    &capture.captured_brightness_thumbnails(),
                );

                std::thread::sleep(POLL_INTERVAL);
            }
        })
        .expect("spawning captured-brightness-publish thread");
}
