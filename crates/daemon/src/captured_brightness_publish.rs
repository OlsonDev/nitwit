//! Publishes a live captured-brightness snapshot (both brightness sources'
//! value + their mip-chain thumbnails) into shared memory for the app window
//! to read, and watches that same shared memory for a "someone's actually
//! watching" flag set by the app window — only paying for the extra
//! webcam/GPU work while that flag is set.

use std::sync::Arc;
use std::time::Duration;

use nitwit_common::{thumbnail_steps, Thumb};
use nitwit_common::captured_brightness_shm::CapturedBrightnessShm;

use crate::capture::LiveScreenCapture;
use crate::webcam::AmbientFeed;
use crate::Captured;

/// How often new frames are passed on while the window is watching, and how
/// often to look for one that is.
const WATCHED_INTERVAL: Duration = Duration::from_millis(16);
const IDLE_INTERVAL: Duration = Duration::from_millis(150);

/// Spawns the publisher thread. Non-fatal to the daemon's core job if the
/// shared-memory file can't be opened — this is optional tooling, not a
/// reason to refuse to start.
pub fn spawn(
    capture: Arc<LiveScreenCapture>,
    ambient: Arc<AmbientFeed>,
) {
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

            // What the last snapshot was made from, to skip making it again.
            let mut published = None;
            loop {
                let (count, color) = shm.requested_thumbnails();
                let previews = match count {
                    0 => [None; 2],
                    _ => shm.requested_previews(),
                };
                capture.set_captured_brightness_enabled(count > 0, color, previews[1]);
                ambient.set_captured_brightness_enabled(count > 0, color, previews[0]);

                let room = ambient.room();
                let from = (count, previews, capture.generation(), ambient.generation(), room);
                if count > 0 && published != Some(from) {
                    let webcam = ambient.thumbnails();
                    let screen = capture.captured_brightness_thumbnails();
                    // In `Source` order.
                    let large = [(&webcam, previews[0]), (&screen, previews[1])].map(|(captured, wanted)| {
                        captured.as_ref()?.preview.as_ref().filter(|_| wanted.is_some())
                    });
                    shm.write_snapshot(
                        room,
                        &row(webcam.as_ref(), ambient.luma(), count),
                        capture.content_luma(),
                        &row(screen.as_ref(), capture.content_luma(), count),
                        large,
                    );
                    published = Some(from);
                } else if count == 0 {
                    published = None;
                }

                std::thread::sleep(if count > 0 { WATCHED_INTERVAL } else { IDLE_INTERVAL });
            }
        })
        .expect("spawning captured-brightness-publish thread");
}

/// One source's row of thumbnails, empty before its first frame. The last one
/// is the mean luma, already worked out for the brightness decision.
fn row(captured: Option<&Captured>, luma: f64, count: usize) -> Vec<Thumb> {
    let Some(captured) = captured else {
        return Vec::new();
    };
    let single = Thumb { width: 1, height: 1, color: false, pixels: vec![luma.round() as u8] };
    thumbnail_steps(captured.finest.clone(), &captured.levels, single, count)
}
