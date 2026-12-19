//! Publishes a live debug snapshot (both brightness sources' value + their
//! mip-chain thumbnails) into shared memory for a debug UI to read, and
//! watches that same shared memory for a "someone's actually watching" flag
//! set by the debug UI — only paying for the extra webcam/GPU work while
//! that flag is set.

use std::sync::Arc;
use std::time::Duration;

use nitwit_common::debug_shm::DebugShm;

use crate::capture::LiveScreenCapture;
use crate::webcam::AmbientFeed;

const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Spawns the publisher thread. Non-fatal to the daemon's core job if the
/// shared-memory file can't be opened — this is optional tooling, not a
/// reason to refuse to start.
pub fn spawn(capture: Arc<LiveScreenCapture>, ambient: Arc<AmbientFeed>) {
    std::thread::Builder::new()
        .name("nitwit-debug-publish".into())
        .spawn(move || {
            let shm = match DebugShm::open() {
                Ok(shm) => shm,
                Err(e) => {
                    eprintln!("nitwit: debug shared-memory unavailable, debug UI won't see live data: {e:#}");
                    return;
                }
            };

            loop {
                let requested = shm.debug_requested();
                capture.set_debug_enabled(requested);
                ambient.set_debug_enabled(requested);

                shm.write_snapshot(
                    ambient.luma(),
                    &ambient.thumbnails(),
                    capture.content_luma(),
                    &capture.debug_thumbnails(),
                );

                std::thread::sleep(POLL_INTERVAL);
            }
        })
        .expect("spawning debug-publish thread");
}
