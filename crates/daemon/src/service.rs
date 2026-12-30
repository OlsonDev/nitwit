//! The daemon's D-Bus service, `dev.nitwit.Daemon`: figures for the window's
//! Devices tab, worked out only when asked for.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use nitwit_common::stats::{Figures, BUS_NAME, OBJECT_PATH};

use crate::capture::LiveScreenCapture;
use crate::webcam::AmbientFeed;
use crate::Signal;

/// Timing a brightness change is the main loop's to do, so that it doesn't set
/// the brightness in the middle of it. This is how it is asked and answers.
#[derive(Default)]
pub struct Measurement {
    wanted: AtomicBool,
    /// Milliseconds to start and to finish.
    pub result: Mutex<(u64, u64)>,
    wake: Arc<Signal>,
}

impl Measurement {
    pub fn new(wake: Arc<Signal>) -> Self {
        Self { wake, ..Default::default() }
    }

    /// True once per request.
    pub fn take_request(&self) -> bool {
        self.wanted.swap(false, Ordering::Relaxed)
    }
}

struct Service {
    capture: Arc<LiveScreenCapture>,
    ambient: Arc<AmbientFeed>,
    measurement: Arc<Measurement>,
}

/// The CPU time this process has used.
fn cpu_ticks() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // The name, in parentheses, may hold spaces; utime and stime are the 12th
    // and 13th fields after it.
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return 0;
    };
    rest.split_whitespace().skip(11).take(2).filter_map(|f| f.parse::<u64>().ok()).sum()
}

#[zbus::interface(name = "dev.nitwit.Daemon")]
impl Service {
    fn figures(&self) -> Figures {
        let (gpu, screen_frames, screen_frame_us) = self.capture.figures();
        let (webcam_reads, webcam_read_us, streaming, camera) = self.ambient.figures();
        let (measured_start_ms, measured_finish_ms) = *self.measurement.result.lock().unwrap();
        Figures {
            gpu,
            screen_frames,
            screen_frame_us,
            webcam_reads,
            webcam_read_us,
            camera,
            streaming,
            cpu_ticks: cpu_ticks(),
            measured_start_ms,
            measured_finish_ms,
        }
    }

    /// Times a change of brightness; the result shows up in `Figures`.
    fn measure(&self) {
        self.measurement.wanted.store(true, Ordering::Relaxed);
        self.measurement.wake.raise();
    }
}

/// Serves for as long as the connection is kept.
pub fn serve(
    capture: Arc<LiveScreenCapture>,
    ambient: Arc<AmbientFeed>,
    measurement: Arc<Measurement>,
) -> Result<zbus::blocking::Connection> {
    Ok(zbus::blocking::connection::Builder::session()?
        .name(BUS_NAME)?
        .serve_at(OBJECT_PATH, Service { capture, ambient, measurement })?
        .build()?)
}
