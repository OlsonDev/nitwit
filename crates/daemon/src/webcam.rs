//! Ambient-light proxy, read from the webcam at its largest size.
//!
//! MJPEG where the camera has it: uncompressed YUYV over USB 2 manages only a
//! few frames a second at 1080p. libjpeg-turbo can decode straight to an
//! eighth of the size, which is all the reading and the thumbnails need, so
//! only the hover preview pays for a larger decode. YUYV is the fallback.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nitwit_common::stats::CameraMode;
use nitwit_common::{fit_size, mip_size, tile_levels, Thumb};
use turbojpeg::{Decompressor, Image, PixelFormat, ScalingFactor};
use v4l::buffer::Type;
use v4l::io::mmap::Stream as MmapStream;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture;
use v4l::{Device, FourCC};

use crate::Captured;

/// How the camera was set up to deliver its frames.
#[derive(Clone, Copy)]
pub struct Mode {
    size: (u32, u32),
    mjpeg: bool,
    /// Frames per second the camera delivers, 0 if it doesn't say.
    fps: u32,
}

/// Sets the camera up for who is looking. While the display is watched, its
/// largest size, in MJPEG if it can. Otherwise only the mean is wanted, which
/// its smallest uncompressed size gives without any decoding.
fn configure(dev: &Device, watched: bool) -> Result<Mode> {
    let sized = |fourcc: &[u8; 4]| {
        let sizes = dev.enum_framesizes(FourCC::new(fourcc)).ok()?;
        let sizes = sizes.into_iter().flat_map(|frame| frame.size.to_discrete());
        let area = |&(w, h): &(u32, u32)| u64::from(w) * u64::from(h);
        let sizes = sizes.map(|size| (size.width, size.height));
        if watched { sizes.max_by_key(area) } else { sizes.min_by_key(area) }
    };
    let preferred = if watched { [b"MJPG", b"YUYV"] } else { [b"YUYV", b"MJPG"] };
    let (fourcc, (width, height)) = preferred
        .into_iter()
        .find_map(|fourcc| Some((fourcc, sized(fourcc)?)))
        .context("the webcam offers neither MJPEG nor YUYV")?;
    let mut fmt = dev.format().context("reading webcam format")?;
    fmt.fourcc = FourCC::new(fourcc);
    fmt.width = width;
    fmt.height = height;
    let set = dev.set_format(&fmt).context("setting webcam format")?;
    // The interval is how long a frame takes, in seconds.
    let fps = dev.params().ok().map_or(0, |p| {
        (p.interval.denominator + p.interval.numerator / 2) / p.interval.numerator.max(1)
    });
    Ok(Mode { size: (set.width, set.height), mjpeg: set.fourcc == FourCC::new(b"MJPG"), fps })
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

/// Grabs one frame using an already-open stream, and publishes it to `feed` —
/// the single point where every frame this daemon ever reads passes through,
/// so the captured-brightness pyramid ([`AmbientFeed`]) is always built from
/// a frame the production path was reading anyway, never from a second,
/// independent open of the device.
pub fn sample_luma(stream: &mut MmapStream, mode: Mode, feed: &AmbientFeed) -> Result<f64> {
    let (buf, meta) = stream.next().context("reading webcam frame")?;
    feed.publish(frame(buf, meta.bytesused, mode), mode);
    Ok(feed.luma())
}

/// The part of a driver's buffer that holds the frame.
fn frame(buf: &[u8], used: u32, mode: Mode) -> &[u8] {
    match used {
        // Some drivers leave it unset for uncompressed frames.
        0 if !mode.mjpeg => buf,
        used => &buf[..(used as usize).min(buf.len())],
    }
}

/// Opens the webcam, grabs exactly one frame, and lets it close on return
/// (the battery-throttled path).
pub fn sample_luma_fresh(feed: &AmbientFeed) -> Result<f64> {
    let dev = Device::new(0).context("opening /dev/video0")?;
    let mode = configure(&dev, feed.watched())?;
    let mut stream =
        MmapStream::with_buffers(&dev, Type::VideoCapture, 4).context("starting webcam stream")?;
    sample_luma(&mut stream, mode, feed)
}

/// A JPEG `frame` of `source` size, decoded at the smallest scale the decoder
/// offers that still covers `to`, gray or BGRA.
fn decode(
    decoder: &mut Decompressor,
    jpeg: &[u8],
    source: (u32, u32),
    to: (u32, u32),
    color: bool,
) -> Result<Thumb> {
    const EIGHTHS: [(usize, usize); 8] =
        [(1, 8), (1, 4), (3, 8), (1, 2), (5, 8), (3, 4), (7, 8), (1, 1)];
    let header = decoder.read_header(jpeg)?;
    anyhow::ensure!(
        (header.width, header.height) == (source.0 as usize, source.1 as usize),
        "a frame of the wrong size"
    );
    let factor = EIGHTHS
        .map(|(num, denom)| ScalingFactor::new(num, denom))
        .into_iter()
        .find(|f| f.scale(header.width) >= to.0 as usize && f.scale(header.height) >= to.1 as usize)
        .unwrap_or(ScalingFactor::ONE);
    decoder.set_scaling_factor(factor)?;
    let scaled = header.scaled(factor);
    let format = if color { PixelFormat::BGRA } else { PixelFormat::GRAY };
    let pitch = scaled.width * Thumb::bytes_per_pixel(color);
    let mut pixels = vec![0u8; pitch * scaled.height];
    decoder.decompress(
        jpeg,
        Image { pixels: &mut pixels[..], width: scaled.width, pitch, height: scaled.height, format },
    )?;
    Ok(Thumb { width: scaled.width as u32, height: scaled.height as u32, color, pixels })
}

/// A frame shrunk to fit within `max`, gray or in color.
fn scaled(
    decoder: &mut Decompressor,
    buf: &[u8],
    mode: Mode,
    max: (u32, u32),
    color: bool,
) -> Result<Thumb> {
    if !mode.mjpeg {
        return Ok(scaled_yuyv(buf, mode.size, max, color));
    }
    let to = fit_size(mode.size, max);
    let full = decode(decoder, buf, mode.size, to, color)?;
    if (full.width, full.height) == to {
        return Ok(full);
    }
    let channels = Thumb::bytes_per_pixel(color);
    let stride = full.width as usize * channels;
    let pixels = area_resize((full.width, full.height), to, channels, |y, out| {
        out.copy_from_slice(&full.pixels[y as usize * stride..][..stride]);
    });
    Ok(Thumb { width: to.0, height: to.1, color, pixels })
}

/// Mean luma (0-255) of a frame.
fn mean_luma(decoder: &mut Decompressor, buf: &[u8], mode: Mode) -> Result<f64> {
    if !mode.mjpeg {
        return Ok(mean_luma_yuyv(buf));
    }
    let eighth = (mode.size.0.div_ceil(8), mode.size.1.div_ceil(8));
    let gray = decode(decoder, buf, mode.size, eighth, false)?;
    let sum: u64 = gray.pixels.iter().map(|&p| u64::from(p)).sum();
    Ok(sum as f64 / gray.pixels.len().max(1) as f64)
}

const CAPTURED_BRIGHTNESS_THUMB_MAX_DIM: u32 = 160;

/// `width`×`height` pixels of `channels` bytes, shrunk to `to` by averaging the
/// area each output pixel covers, so that every source pixel counts and none
/// twice. `row` fills in one source row.
fn area_resize(
    (width, height): (u32, u32),
    to: (u32, u32),
    channels: usize,
    mut row: impl FnMut(u32, &mut [u8]),
) -> Vec<u8> {
    let (to_w, to_h) = (to.0.min(width), to.1.min(height));
    if width % to_w == 0 && height % to_h == 0 {
        return block_average((width, height), (to_w, to_h), channels, row);
    }
    // In units of 1/`to` of a source pixel, source pixel `i` covers
    // `i * to..(i + 1) * to` and output pixel `d` covers `d * from..`, so the
    // overlaps are whole numbers. Returns the output pixel, its share, and the
    // next one's.
    let split = |i: u32, from: u32, to: u32| {
        let (start, end) = (i * to, (i + 1) * to);
        let cell = start / from;
        let first = end.min((cell + 1) * from) - start;
        (cell as usize, first, to - first)
    };
    let columns: Vec<_> = (0..width).map(|x| split(x, width, to_w)).collect();
    let stride = to_w as usize * channels;
    let mut sums = vec![0u32; stride * to_h as usize];
    let mut source = vec![0u8; width as usize * channels];
    let mut shrunk = vec![0u32; stride];
    for y in 0..height {
        row(y, &mut source);
        shrunk.fill(0);
        for (pixel, &(cell, first, rest)) in source.chunks_exact(channels).zip(&columns) {
            for (c, &v) in pixel.iter().enumerate() {
                shrunk[cell * channels + c] += u32::from(v) * first;
                if rest > 0 {
                    shrunk[(cell + 1) * channels + c] += u32::from(v) * rest;
                }
            }
        }
        let (cell, first, rest) = split(y, height, to_h);
        for (sum, &v) in sums[cell * stride..].iter_mut().zip(&shrunk) {
            *sum += v * first;
        }
        if rest > 0 {
            for (sum, &v) in sums[(cell + 1) * stride..].iter_mut().zip(&shrunk) {
                *sum += v * rest;
            }
        }
    }
    let area = width * height;
    sums.into_iter().map(|s| ((s + area / 2) / area) as u8).collect()
}

/// [`area_resize`] for a whole number of source pixels per output pixel, each
/// way, which is what the first thumbnail needs on every frame.
fn block_average(
    (width, height): (u32, u32),
    (to_w, to_h): (u32, u32),
    channels: usize,
    mut row: impl FnMut(u32, &mut [u8]),
) -> Vec<u8> {
    let (across, down) = (width / to_w, height / to_h);
    let stride = to_w as usize * channels;
    let mut sums = vec![0u32; stride * to_h as usize];
    let mut source = vec![0u8; width as usize * channels];
    for y in 0..height {
        row(y, &mut source);
        let out = &mut sums[(y / down) as usize * stride..][..stride];
        for (cell, block) in out
            .chunks_exact_mut(channels)
            .zip(source.chunks_exact(across as usize * channels))
        {
            for pixel in block.chunks_exact(channels) {
                for (sum, &v) in cell.iter_mut().zip(pixel) {
                    *sum += u32::from(v);
                }
            }
        }
    }
    let area = across * down;
    sums.into_iter().map(|s| ((s + area / 2) / area) as u8).collect()
}

/// [`scaled`] for a YUYV frame.
fn scaled_yuyv(buf: &[u8], size: (u32, u32), max: (u32, u32), color: bool) -> Thumb {
    let (width, height) = fit_size(size, max);
    let stride = size.0 as usize * 2;
    let line = |y: u32| &buf[y as usize * stride..][..stride];
    let pixels = if color {
        let yuv = area_resize(size, (width, height), 3, |y, out| {
            // A YUYV pair of pixels shares one U and one V.
            for (two, pair) in out.chunks_exact_mut(6).zip(line(y).chunks_exact(4)) {
                two.copy_from_slice(&[pair[0], pair[1], pair[3], pair[2], pair[1], pair[3]]);
            }
        });
        yuv.chunks_exact(3).flat_map(|p| bgra(p[0], p[1], p[2])).collect()
    } else {
        area_resize(size, (width, height), 1, |y, out| {
            for (o, pair) in out.iter_mut().zip(line(y).chunks_exact(2)) {
                *o = pair[0];
            }
        })
    };
    Thumb { width, height, color, pixels }
}

/// A gray image's luma, from BGRA with the weights the YUV conversion came from.
fn gray(thumb: Thumb) -> Thumb {
    if !thumb.color {
        return thumb;
    }
    let pixels = thumb
        .pixels
        .chunks_exact(4)
        .map(|p| {
            let [b, g, r] = [p[0], p[1], p[2]].map(u32::from);
            ((29 * b + 150 * g + 77 * r + 128) >> 8) as u8
        })
        .collect();
    Thumb { color: false, pixels, ..thumb }
}

/// The next mip level of a gray image: each pixel the average of four.
fn halved(thumb: &Thumb) -> Thumb {
    let (width, height) = mip_size((thumb.width, thumb.height), 1);
    let at = |x: u32, y: u32| {
        let (x, y) = (x.min(thumb.width - 1), y.min(thumb.height - 1));
        u32::from(thumb.pixels[(y * thumb.width + x) as usize])
    };
    let pixels = (0..height)
        .flat_map(|y| (0..width).map(move |x| (2 * x, 2 * y)))
        .map(|(x, y)| ((at(x, y) + at(x + 1, y) + at(x, y + 1) + at(x + 1, y + 1) + 2) / 4) as u8)
        .collect();
    Thumb { width, height, color: false, pixels }
}

/// The thumbnail levels of a `source`-sized frame, halved down from `frame`,
/// which is that frame in gray and already shrunk some of the way.
fn mip_chain(frame: Thumb, source: (u32, u32)) -> Vec<Thumb> {
    let levels = tile_levels(source);
    let size = |t: &Thumb| (t.width, t.height);
    let mut level = match (0..=levels.start).find(|&l| mip_size(source, l) == size(&frame)) {
        Some(at) => (at..levels.start).fold(frame, |finer, _| halved(&finer)),
        // Not itself a level, so go straight to the first one wanted.
        None => {
            let to = mip_size(source, levels.start);
            let width = frame.width as usize;
            let pixels = area_resize(size(&frame), to, 1, |y, out| {
                out.copy_from_slice(&frame.pixels[y as usize * width..][..width]);
            });
            Thumb { width: to.0, height: to.1, color: false, pixels }
        }
    };
    let mut chain = Vec::with_capacity(levels.len());
    for _ in levels {
        let next = halved(&level);
        chain.push(std::mem::replace(&mut level, next));
    }
    chain
}

/// What the captured-brightness display is made from, out of one webcam frame.
fn captured_from(
    decoder: &mut Decompressor,
    buf: &[u8],
    mode: Mode,
    color: bool,
    preview: Option<(u32, u32)>,
) -> Result<(Captured, f64)> {
    let size = mode.size;
    anyhow::ensure!(
        mode.mjpeg || buf.len() >= size.0 as usize * size.1 as usize * 2,
        "a short frame"
    );
    let dim = CAPTURED_BRIGHTNESS_THUMB_MAX_DIM;
    let to = fit_size(size, (dim, dim));
    // Decoded once, for both the first thumbnail and the mip levels.
    let frame = if mode.mjpeg {
        decode(decoder, buf, size, to, color)?
    } else {
        scaled_yuyv(buf, size, mip_size(size, tile_levels(size).start), color)
    };
    let finest = if !mode.mjpeg {
        scaled_yuyv(buf, size, to, color)
    } else if (frame.width, frame.height) == to {
        frame.clone()
    } else {
        let channels = Thumb::bytes_per_pixel(color);
        let stride = frame.width as usize * channels;
        let pixels = area_resize((frame.width, frame.height), to, channels, |y, out| {
            out.copy_from_slice(&frame.pixels[y as usize * stride..][..stride]);
        });
        Thumb { width: to.0, height: to.1, color, pixels }
    };
    let frame = gray(frame);
    // Averaging keeps the mean, so this is the frame's too.
    let sum: u64 = frame.pixels.iter().map(|&p| u64::from(p)).sum();
    let luma = sum as f64 / frame.pixels.len().max(1) as f64;
    let levels = mip_chain(frame, size);
    let preview = preview.map(|max| scaled(decoder, buf, mode, max, color)).transpose()?;
    Ok((Captured { finest, levels, preview }, luma))
}

/// One full-range BT.601 YUV sample as opaque BGRA.
fn bgra(y: u8, u: u8, v: u8) -> [u8; 4] {
    let (y, u, v) = (i32::from(y), i32::from(u) - 128, i32::from(v) - 128);
    let clamp = |c: i32| c.clamp(0, 255) as u8;
    [
        clamp(y + ((454 * u) >> 8)),
        clamp(y - ((88 * u + 183 * v) >> 8)),
        clamp(y + ((359 * v) >> 8)),
        255,
    ]
}

/// The daemon's single, shared view of "the latest webcam frame" — there is
/// exactly one place that ever opens `/dev/video0` (whichever of
/// [`sample_luma`] or [`sample_luma_fresh`] the main loop is using for the
/// current power state), and every frame it reads gets published here.
///
/// This exists so the captured-brightness pyramid can be shown live without
/// a second, independent open of the device: V4L2 only allows one capture
/// session on a webcam at a time, so a separate thread opening the same
/// device the production loop already holds open would just fail with
/// `EBUSY`. Instead, [`captured_brightness_publish`](crate::captured_brightness_publish)
/// only flips `captured_brightness_enabled` here based on whether the app
/// window has asked for data — the expensive pyramid build then happens
/// inline, on whatever cadence the main loop already samples the webcam at,
/// with zero extra device access.
pub struct AmbientFeed {
    luma: AtomicU64,
    thumbs: Mutex<Option<Captured>>,
    /// The preview size wanted, width in the high half; 0 for none.
    preview: AtomicU64,
    /// Counts the thumbnails stored, so readers can skip unchanged ones.
    generation: AtomicU64,
    /// Counts the readings taken.
    readings: AtomicU64,
    /// The latest reading with the screen's glow taken out, as the main loop
    /// worked it out.
    room: AtomicU64,
    captured_brightness_enabled: AtomicBool,
    again: AtomicBool,
    color: AtomicBool,
    /// Milliseconds between readings of a stream nobody is watching.
    interval_ms: AtomicU64,
    reads: AtomicU64,
    /// A running average of the time one takes, as `f64` bits.
    read_us: AtomicU64,
    streaming: AtomicBool,
    mode: Mutex<Option<Mode>>,
    /// Made on the first frame; with when the reading was last taken.
    decoder: Mutex<Option<(Decompressor, Instant)>>,
}

/// How often the reading is taken from a stream nobody is watching, on AC.
pub const UNWATCHED_INTERVAL: Duration = Duration::from_secs(5);

impl AmbientFeed {
    pub fn new() -> Self {
        Self {
            luma: AtomicU64::new(f64::to_bits(128.0)),
            thumbs: Mutex::new(None),
            preview: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            readings: AtomicU64::new(0),
            room: AtomicU64::new(f64::to_bits(128.0)),
            captured_brightness_enabled: AtomicBool::new(false),
            again: AtomicBool::new(false),
            color: AtomicBool::new(false),
            interval_ms: AtomicU64::new(UNWATCHED_INTERVAL.as_millis() as u64),
            reads: AtomicU64::new(0),
            read_us: AtomicU64::new(0),
            streaming: AtomicBool::new(false),
            mode: Mutex::new(None),
            decoder: Mutex::new(None),
        }
    }

    pub fn set_captured_brightness_enabled(
        &self,
        enabled: bool,
        color: bool,
        preview: Option<(u32, u32)>,
    ) {
        let packed = preview.map_or(0, |(w, h)| u64::from(w) << 32 | u64::from(h));
        self.preview.store(packed, Ordering::Relaxed);
        self.color.store(color, Ordering::Relaxed);
        self.captured_brightness_enabled
            .store(enabled, Ordering::Relaxed);
        if !enabled {
            // So the next watcher isn't shown what the last one saw.
            *self.thumbs.lock().unwrap() = None;
        }
    }

    fn watched(&self) -> bool {
        self.captured_brightness_enabled.load(Ordering::Relaxed)
    }

    pub fn set_interval(&self, interval: Duration) {
        self.interval_ms.store(interval.as_millis() as u64, Ordering::Relaxed);
    }

    /// Readings so far, microseconds each has lately taken, whether the camera
    /// is streaming, and the mode it is or was last in.
    pub fn figures(&self) -> (u64, f64, bool, CameraMode) {
        let mode = self.mode.lock().unwrap().map_or_else(CameraMode::default, |mode| CameraMode {
            format: if mode.mjpeg { "MJPG" } else { "YUYV" }.into(),
            width: mode.size.0,
            height: mode.size.1,
            fps: mode.fps,
        });
        (
            self.reads.load(Ordering::Relaxed),
            f64::from_bits(self.read_us.load(Ordering::Relaxed)),
            self.streaming.load(Ordering::Relaxed),
            mode,
        )
    }

    /// Has the next frame from an open stream read, however recent the last.
    pub fn read_again(&self) {
        self.again.store(true, Ordering::Relaxed);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn readings(&self) -> u64 {
        self.readings.load(Ordering::Acquire)
    }

    pub fn room(&self) -> f64 {
        f64::from_bits(self.room.load(Ordering::Relaxed))
    }

    pub fn set_room(&self, luma: f64) {
        self.room.store(luma.to_bits(), Ordering::Relaxed);
    }

    fn set_luma(&self, luma: f64) {
        self.luma.store(luma.to_bits(), Ordering::Relaxed);
        self.readings.fetch_add(1, Ordering::Release);
    }

    pub fn luma(&self) -> f64 {
        f64::from_bits(self.luma.load(Ordering::Relaxed))
    }

    /// What the latest frame provides for the display.
    pub fn thumbnails(&self) -> Option<Captured> {
        self.thumbs.lock().unwrap().clone()
    }

    /// Whether a drained frame is worth decoding: every one while the display
    /// is being watched, otherwise one every so often (see `set_interval`).
    fn wants_frame(&self) -> bool {
        self.watched()
            || self.again.swap(false, Ordering::Relaxed)
            || self
                .decoder
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|(_, last)| last.elapsed() >= Duration::from_millis(self.interval_ms.load(Ordering::Relaxed)))
    }

    /// A frame that doesn't decode leaves the last one's results in place.
    fn publish(&self, buf: &[u8], mode: Mode) {
        *self.mode.lock().unwrap() = Some(mode);
        let started = Instant::now();
        self.process(buf, mode);
        let us = started.elapsed().as_secs_f64() * 1e6;
        let average = f64::from_bits(self.read_us.load(Ordering::Relaxed));
        let average = if average == 0.0 { us } else { average * 0.9 + us * 0.1 };
        self.read_us.store(average.to_bits(), Ordering::Relaxed);
        self.reads.fetch_add(1, Ordering::Relaxed);
    }

    fn process(&self, buf: &[u8], mode: Mode) {
        let mut slot = self.decoder.lock().unwrap();
        if slot.is_none() {
            let made = Decompressor::new().and_then(|mut d| {
                // Cameras often pad or cut a frame in ways worth only a warning.
                d.set_accept_warnings(true);
                Ok(d)
            });
            match made {
                Ok(decoder) => *slot = Some((decoder, Instant::now())),
                Err(e) => {
                    nitwit_common::log::error("webcam", format!("no JPEG decoder: {e:#}"));
                    return;
                }
            }
        }
        let Some((decoder, last)) = slot.as_mut() else {
            return;
        };
        *last = Instant::now();
        if !self.captured_brightness_enabled.load(Ordering::Relaxed) {
            if let Ok(luma) = mean_luma(decoder, buf, mode) {
                self.set_luma(luma);
            }
            return;
        }
        let color = self.color.load(Ordering::Relaxed);
        let packed = self.preview.load(Ordering::Relaxed);
        let preview = (packed != 0).then_some(((packed >> 32) as u32, packed as u32));
        // The thumbnails' decode serves the reading too.
        if let Ok((captured, luma)) = captured_from(decoder, buf, mode, color, preview) {
            self.set_luma(luma);
            *self.thumbs.lock().unwrap() = Some(captured);
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Default for AmbientFeed {
    fn default() -> Self {
        Self::new()
    }
}

/// Keeps one open stream continuously drained in the background (the AC
/// path): without this, a stream that's only read once every
/// `ac_interval_ms` lets the driver's small buffer ring fill up and stall,
/// so the next read returns a frame that's already seconds stale. Draining
/// as fast as the camera delivers frames (here, published into an
/// [`AmbientFeed`] on every one) keeps whatever [`AmbientFeed::luma`] last
/// saw only one frame-interval old, however rarely the main loop actually
/// asks for it.
pub struct WebcamDrain {
    stop: Arc<AtomicBool>,
}

impl WebcamDrain {
    pub fn start(ambient: Arc<AmbientFeed>) -> Result<Self> {
        let mut watched = ambient.watched();
        let mut open = Some(open_persistent(watched)?);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("nitwit-webcam-drain".into())
            .spawn(move || {
                ambient.streaming.store(true, Ordering::Relaxed);
                while !thread_stop.load(Ordering::Relaxed) {
                    // The camera has to be opened again to change its format.
                    if watched != ambient.watched() {
                        watched = ambient.watched();
                        if let Some((dev, stream, _)) = open.take() {
                            drop(stream);
                            drop(dev);
                        }
                        ambient.read_again();
                    }
                    let Some((_, stream, mode)) = open.as_mut() else {
                        match open_persistent(watched) {
                            Ok(opened) => open = Some(opened),
                            Err(e) => {
                                nitwit_common::log::error("webcam", format!("reopening failed: {e:#}"));
                                std::thread::sleep(Duration::from_secs(1));
                            }
                        }
                        continue;
                    };
                    match stream.next() {
                        Ok((buf, meta)) => {
                            if ambient.wants_frame() {
                                ambient.publish(frame(buf, meta.bytesused, *mode), *mode);
                            }
                        }
                        Err(e) => {
                            nitwit_common::log::error("webcam", format!("drain thread stopping: {e:#}"));
                            break;
                        }
                    }
                }
                // The stream borrows the device, so it goes first.
                if let Some((dev, stream, _)) = open {
                    drop(stream);
                    drop(dev);
                }
                ambient.streaming.store(false, Ordering::Relaxed);
            })
            .context("spawning webcam drain thread")?;
        Ok(Self { stop })
    }
}

impl Drop for WebcamDrain {
    fn drop(&mut self) {
        // Lets the thread notice on its next frame and exit, which drops
        // the device/stream and releases it.
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Opens the webcam and starts a stream that stays alive across repeated
/// `sample_luma` calls (the AC path — avoid reopening the device every poll).
pub fn open_persistent(watched: bool) -> Result<(Device, MmapStream<'static>, Mode)> {
    let dev = Device::new(0).context("opening /dev/video0")?;
    let mode = configure(&dev, watched)?;
    // SAFETY: `dev` and `stream` are always kept and dropped together by the
    // caller (same tuple, same scope), so the borrow `MmapStream` holds on
    // `dev` is valid for as long as the 'static-typed stream is actually used.
    let stream: MmapStream<'static> = unsafe {
        std::mem::transmute(
            MmapStream::with_buffers(&dev, Type::VideoCapture, 4)
                .context("starting webcam stream")?,
        )
    };
    Ok((dev, stream, mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_averaged_down_keeping_its_shape() {
        // Columns alternate black and white, with no color in them: skipping
        // pixels would give one or the other, averaging gives the middle.
        let buf: Vec<u8> = [0, 128, 255, 128].repeat(1920 * 1080 / 2);
        let mode = Mode { size: (1920, 1080), mjpeg: false, fps: 30 };
        let mut decoder = Decompressor::new().unwrap();
        let got = captured_from(&mut decoder, &buf, mode, false, Some((1000, 1000))).unwrap().0;
        let size = |t: &Thumb| (t.width, t.height);
        assert_eq!(size(&got.finest), (160, 90));
        assert_eq!(
            got.levels.iter().map(size).collect::<Vec<_>>(),
            [(120, 67), (60, 33), (30, 16), (15, 8), (7, 4)]
        );
        assert_eq!(size(got.preview.as_ref().unwrap()), (1000, 563));
        assert!(got.finest.pixels.iter().all(|&p| (127..=128).contains(&p)));
        let color = captured_from(&mut decoder, &buf, mode, true, None).unwrap().0.finest;
        assert!(color.pixels.chunks(4).all(|p| (127..=128).contains(&p[1]) && p[3] == 255));
        // Pure red lands in the third byte, not the first.
        let [b, g, r, _] = bgra(76, 85, 255);
        assert!(b < 4 && g < 4 && r > 250);
    }

    #[test]
    fn a_jpeg_frame_is_decoded_no_larger_than_needed() {
        // The same stripes, compressed.
        let stripes: Vec<u8> = [0u8, 255].repeat(1920 * 1080 / 2);
        let jpeg = turbojpeg::compress(
            Image {
                pixels: &stripes[..],
                width: 1920,
                pitch: 1920,
                height: 1080,
                format: PixelFormat::GRAY,
            },
            95,
            turbojpeg::Subsamp::Gray,
        )
        .unwrap();
        let mode = Mode { size: (1920, 1080), mjpeg: true, fps: 30 };
        let mut decoder = Decompressor::new().unwrap();
        assert!((mean_luma(&mut decoder, &jpeg, mode).unwrap() - 127.5).abs() < 2.0);
        let (got, luma) =
            captured_from(&mut decoder, &jpeg, mode, true, Some((1000, 1000))).unwrap();
        assert!((luma - 127.5).abs() < 2.0);
        let size = |t: &Thumb| (t.width, t.height);
        assert_eq!(size(&got.finest), (160, 90));
        assert_eq!(
            got.levels.iter().map(size).collect::<Vec<_>>(),
            [(120, 67), (60, 33), (30, 16), (15, 8), (7, 4)]
        );
        assert_eq!(size(got.preview.as_ref().unwrap()), (1000, 563));
        assert!(got.finest.pixels.chunks(4).all(|p| p[1].abs_diff(127) <= 2 && p[3] == 255));
    }
}
