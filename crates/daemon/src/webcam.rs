//! Ambient-light proxy, read from the webcam as raw YUYV — not MJPEG.
//!
//! This camera (and most UVC webcams) exposes both a compressed MJPG format
//! and a raw YUYV 4:2:2 format. YUYV interleaves `Y0 U Y1 V` per pixel pair,
//! so the luma (brightness) samples are just every other byte — no JPEG
//! decode, no Huffman parsing, no IDCT, nothing to wake a hardware decoder
//! for. At the ~5fps this is sampled, that's effectively free on CPU.

use anyhow::{Context, Result};
use nitwit_common::GrayThumb;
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
/// An iterator-chain rewrite (fixed trip count, no in-loop early exit) was
/// tried first, on the theory that LLVM's vectorizer specifically refuses to
/// vectorize loops with an early exit. It didn't help — this is a strided
/// "every other byte" gather, and LLVM apparently won't auto-vectorize that
/// shape regardless. This is the hand-written AVX2 version instead, used
/// when the CPU actually supports it (checked at runtime — this binary isn't
/// compiled with `target-cpu=native`, so it has to stay safe to run on a CPU
/// without AVX2 too), falling back to the plain scalar sum otherwise.
///
/// Benchmarked on one real captured 640x480 frame (`examples/bench_luma.rs`):
/// 40.9us scalar vs. 8.8us AVX2, a 4.65x speedup, sums verified identical.
pub fn mean_luma_yuyv(buf: &[u8]) -> f64 {
    if buf.is_empty() {
        return 255.0;
    }
    let count = buf.len() / 2;
    let sum: u64 = sum_y_samples(buf);
    sum as f64 / count as f64
}

fn sum_y_samples(buf: &[u8]) -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") {
            return unsafe { sum_y_samples_avx2(buf) };
        }
    }
    sum_y_samples_scalar(buf)
}

/// Public mainly so the `bench_luma` example can compare it directly against
/// [`sum_y_samples_simd`] on a real captured frame.
pub fn sum_y_samples_scalar(buf: &[u8]) -> u64 {
    buf.chunks_exact(2).map(|pair| pair[0] as u64).sum()
}

/// Safe wrapper around the AVX2 path, for the benchmark example — panics if
/// the CPU doesn't actually support AVX2, since the point is to measure it,
/// not to silently fall back.
#[cfg(target_arch = "x86_64")]
pub fn sum_y_samples_simd(buf: &[u8]) -> u64 {
    assert!(
        is_x86_feature_detected!("avx2"),
        "AVX2 not available on this CPU"
    );
    unsafe { sum_y_samples_avx2(buf) }
}

/// YUYV packs `Y0 U Y1 V` per pixel pair, so in every 16-bit little-endian
/// lane the *low* byte is always a Y sample and the *high* byte is always
/// chroma (U or V) — regardless of whether that 16-bit lane came from the
/// first or second pixel of the pair. That means "zero out the high byte of
/// every 16-bit lane, then sum all the bytes" is exactly "sum the Y samples,
/// ignore the chroma" — and `vpsadbw` (`_mm256_sad_epu8`) computes "sum of
/// absolute difference from zero, per 8-byte group" in one instruction,
/// which for already-zeroed chroma bytes is just the byte sum we want.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn sum_y_samples_avx2(buf: &[u8]) -> u64 {
    use std::arch::x86_64::*;

    let chroma_masked_out = _mm256_set1_epi16(0x00FF);
    let zero = _mm256_setzero_si256();
    let mut acc = _mm256_setzero_si256();

    let chunks = buf.chunks_exact(32);
    let remainder = chunks.remainder();
    for chunk in chunks {
        // SAFETY: `chunk` is exactly 32 bytes (`chunks_exact(32)`), satisfying
        // `_mm256_loadu_si256`'s only requirement (a valid, readable 32-byte
        // range — it doesn't need alignment despite the name).
        let v = unsafe { _mm256_loadu_si256(chunk.as_ptr() as *const __m256i) };
        let y_only = _mm256_and_si256(v, chroma_masked_out);
        let partial_sums = _mm256_sad_epu8(y_only, zero);
        acc = _mm256_add_epi64(acc, partial_sums);
    }

    let mut lanes = [0u64; 4];
    // SAFETY: `lanes` is a 32-byte-sized, 8-byte-aligned local array — a
    // valid destination for a 32-byte unaligned store.
    unsafe { _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, acc) };
    let simd_sum: u64 = lanes.iter().sum();

    simd_sum + sum_y_samples_scalar(remainder)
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

/// Debug-only: builds a software box-filter averaging pyramid from one fresh
/// webcam frame, down to 1x1, and returns ~5 evenly-spaced stages of it as
/// grayscale thumbnails — the same box-filter-averaging idea as the screen's
/// GPU mip chain, just done on the CPU since this buffer never touches the
/// GPU. Nothing in the production ambient-light path (`sample_luma`,
/// `sample_luma_fresh`) calls this — it costs real CPU time to build the
/// whole pyramid instead of just summing, so it only runs when the debug UI
/// actually asks for it.
pub fn capture_debug_pyramid() -> Result<Vec<GrayThumb>> {
    let dev = Device::new(0).context("opening /dev/video0")?;
    configure(&dev)?;
    let mut stream =
        MmapStream::with_buffers(&dev, Type::VideoCapture, 4).context("starting webcam stream")?;
    let (buf, _meta) = stream.next().context("reading webcam frame")?;

    let mut level: Vec<u8> = buf.chunks_exact(2).map(|pair| pair[0]).collect();
    let (mut w, mut h) = (WIDTH, HEIGHT);

    let mut chain = vec![GrayThumb {
        width: w,
        height: h,
        pixels: level.clone(),
    }];
    while w > 1 || h > 1 {
        let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
        let mut next = vec![0u8; (nw * nh) as usize];
        for y in 0..nh {
            for x in 0..nw {
                let (x0, y0) = ((x * 2).min(w - 1), (y * 2).min(h - 1));
                let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
                let sum = level[(y0 * w + x0) as usize] as u32
                    + level[(y0 * w + x1) as usize] as u32
                    + level[(y1 * w + x0) as usize] as u32
                    + level[(y1 * w + x1) as usize] as u32;
                next[(y * nw + x) as usize] = (sum / 4) as u8;
            }
        }
        level = next;
        w = nw;
        h = nh;
        chain.push(GrayThumb {
            width: w,
            height: h,
            pixels: level.clone(),
        });
    }

    Ok(pick_evenly_spaced(chain, 5))
}

/// Picks up to `count` evenly-spaced entries from `chain`, always keeping the
/// first (full-res) and last (1x1) stages.
fn pick_evenly_spaced(chain: Vec<GrayThumb>, count: usize) -> Vec<GrayThumb> {
    let n = chain.len();
    if n <= count {
        return chain;
    }
    (0..count)
        .map(|i| i * (n - 1) / (count - 1))
        .map(|idx| chain[idx].clone())
        .collect()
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
