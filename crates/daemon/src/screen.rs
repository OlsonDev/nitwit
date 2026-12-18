//! "How bright/white is what's currently on screen", via KWin's own
//! `ScreenShot2` D-Bus interface — not a `spectacle` subprocess, not a PNG
//! file on disk. KWin writes raw pixel bytes directly into a file descriptor
//! we hand it, and tells us the width/height/stride/pixel format via the
//! reply. No image-decode library is needed at all.
//!
//! This is a stopgap for the eventual portal/PipeWire dmabuf live stream
//! (see README) — it's a one-shot "give me the current frame" call, not a
//! continuous feed. Good enough to get the daemon doing something real while
//! that bigger piece is built.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsFd;

use anyhow::{Context, Result};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

pub struct ScreenShot {
    conn: Connection,
}

impl ScreenShot {
    pub fn connect() -> Result<Self> {
        Ok(Self {
            conn: Connection::session().context("connecting to session bus")?,
        })
    }

    /// Mean luma (0-255) of the active screen's current content.
    pub fn sample_luma(&self) -> Result<f64> {
        let proxy = zbus::blocking::Proxy::new(
            &self.conn,
            "org.kde.KWin",
            "/org/kde/KWin/ScreenShot2",
            "org.kde.KWin.ScreenShot2",
        )?;

        let mut file = tempfile::tempfile().context("creating scratch fd for screenshot")?;
        let options: HashMap<String, Value> = HashMap::new();
        let fd = zbus::zvariant::Fd::from(file.as_fd());

        let results: HashMap<String, OwnedValue> = proxy
            .call("CaptureActiveScreen", &(options, fd))
            .context("calling KWin ScreenShot2.CaptureActiveScreen")?;

        let width = get_u32(&results, "width")?;
        let height = get_u32(&results, "height")?;
        let stride = get_u32(&results, "stride")?;

        file.seek(SeekFrom::Start(0))?;
        let mut buf = vec![0u8; (stride as u64 * height as u64) as usize];
        file.read_exact(&mut buf).context("reading screenshot buffer")?;

        Ok(mean_luma_packed32(&buf, width, height, stride))
    }
}

fn get_u32(map: &HashMap<String, OwnedValue>, key: &str) -> Result<u32> {
    map.get(key)
        .and_then(|v| u32::try_from(v).ok())
        .with_context(|| format!("missing/invalid '{key}' in ScreenShot2 reply"))
}

/// Averages the color channels of a packed 32-bit-per-pixel buffer (covers
/// RGBX8888, BGRX8888, and friends — for a *brightness average* the channel
/// order genuinely doesn't matter, only that bytes 0-2 of each pixel are
/// R/G/B in some order and byte 3 is padding/alpha). Respects `stride`
/// rather than assuming it equals `width * 4`, since compositors are free to
/// pad rows.
fn mean_luma_packed32(buf: &[u8], width: u32, height: u32, stride: u32) -> f64 {
    let stride = stride as usize;
    let row_width_bytes = (width as usize * 4).min(stride);

    // Clamp the row count *before* the loop starts, rather than `break`ing
    // out of it mid-iteration: an in-loop early exit is exactly what LLVM's
    // vectorizer refuses to touch ("Cannot vectorize early exit loop"), since
    // it can't prove the iteration count up front. `chunks_exact` here gives
    // it a fixed, known trip count instead.
    let safe_height = (height as usize).min(buf.len() / stride.max(1));

    let mut sum: u64 = 0;
    let mut count: u64 = 0;
    for row_buf in buf.chunks_exact(stride).take(safe_height) {
        for px in row_buf[..row_width_bytes].chunks_exact(4) {
            // Unweighted average of the three color bytes. Good enough for
            // "is this bright/white", and avoids caring which byte is R vs B.
            sum += px[0] as u64 + px[1] as u64 + px[2] as u64;
            count += 3;
        }
    }
    if count == 0 {
        0.0
    } else {
        sum as f64 / count as f64
    }
}
