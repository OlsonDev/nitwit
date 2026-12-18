//! Ambient-light proxy, read from the webcam as raw YUYV — not MJPEG.
//!
//! This camera (and most UVC webcams) exposes both a compressed MJPG format
//! and a raw YUYV 4:2:2 format. YUYV interleaves `Y0 U Y1 V` per pixel pair,
//! so the luma (brightness) samples are just every other byte — no JPEG
//! decode, no Huffman parsing, no IDCT, nothing to wake a hardware decoder
//! for. At the ~5fps this is sampled, that's effectively free on CPU.

use anyhow::{Context, Result};
use v4l::buffer::Type;
use v4l::io::mmap::Stream as MmapStream;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture;
use v4l::{Device, FourCC};

const WIDTH: u32 = 640;
const HEIGHT: u32 = 480;

fn configure(dev: &Device) -> Result<()> {
    let mut fmt = dev.format().context("reading webcam format")?;
    fmt.fourcc = FourCC::new(b"YUYV");
    fmt.width = WIDTH;
    fmt.height = HEIGHT;
    dev.set_format(&fmt).context("setting webcam format")?;
    Ok(())
}

/// Mean luma (0-255) of one YUYV frame: every even byte is a Y sample.
///
/// Written as a fixed-trip-count iterator chain rather than a manual
/// `while i < buf.len()` loop: a hand-rolled loop with its own bounds check
/// is an "early exit" as far as LLVM's vectorizer is concerned, and it
/// refuses to vectorize those outright. `chunks_exact` has a length LLVM can
/// see at loop entry, which is what the vectorizer actually needs to turn
/// this into packed SIMD loads/adds.
fn mean_luma_yuyv(buf: &[u8]) -> f64 {
    if buf.is_empty() {
        return 255.0;
    }
    let count = buf.len() / 2;
    let sum: u64 = buf.chunks_exact(2).map(|pair| pair[0] as u64).sum();
    sum as f64 / count as f64
}

/// Grabs one frame using an already-open stream (the AC/"keep it open" path).
pub fn sample_luma(stream: &mut MmapStream) -> Result<f64> {
    let (buf, _meta) = stream.next().context("reading webcam frame")?;
    Ok(mean_luma_yuyv(buf))
}

/// Opens the webcam, grabs exactly one frame, and lets it close on return
/// (the battery-throttled path).
pub fn sample_luma_fresh() -> Result<f64> {
    let dev = Device::new(0).context("opening /dev/video0")?;
    configure(&dev)?;
    let mut stream =
        MmapStream::with_buffers(&dev, Type::VideoCapture, 4).context("starting webcam stream")?;
    sample_luma(&mut stream)
}

/// Opens the webcam and starts a stream that stays alive across repeated
/// `sample_luma` calls (the AC path — avoid reopening the device every poll).
pub fn open_persistent() -> Result<(Device, MmapStream<'static>)> {
    let dev = Device::new(0).context("opening /dev/video0")?;
    configure(&dev)?;
    // SAFETY: `dev` and `stream` are always kept and dropped together by the
    // caller (same tuple, same scope), so the borrow `MmapStream` holds on
    // `dev` is valid for as long as the 'static-typed stream is actually used.
    let stream: MmapStream<'static> = unsafe {
        std::mem::transmute(
            MmapStream::with_buffers(&dev, Type::VideoCapture, 4)
                .context("starting webcam stream")?,
        )
    };
    Ok((dev, stream))
}
