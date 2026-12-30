//! What only the daemon knows, as the window's Devices tab asks it over D-Bus.
//! Everything else on that tab the window reads for itself.

use serde::{Deserialize, Serialize};
use zbus::zvariant::Type;

pub const BUS_NAME: &str = "dev.nitwit.Daemon";
pub const OBJECT_PATH: &str = "/dev/nitwit/Daemon";

/// The camera's mode, while it is streaming or was last.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Type)]
pub struct CameraMode {
    /// `MJPG` or `YUYV`; empty before the camera has been used.
    pub format: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, Type)]
pub struct Figures {
    pub gpu: String,
    /// Screen frames handled since the daemon started.
    pub screen_frames: u64,
    pub screen_frame_us: f64,
    /// Webcam frames read (decoded or averaged) since the daemon started.
    pub webcam_reads: u64,
    pub webcam_read_us: f64,
    pub camera: CameraMode,
    pub streaming: bool,
    /// The daemon's CPU time, in the kernel's hundredths of a second.
    pub cpu_ticks: u64,
    /// How long the panel took to start and to finish following a change of
    /// brightness, in milliseconds; both 0 before it has been measured.
    pub measured_start_ms: u64,
    pub measured_finish_ms: u64,
}
