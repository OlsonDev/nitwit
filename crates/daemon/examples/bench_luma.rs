//! Benchmarks the scalar vs. hand-written AVX2 Y-sample sum on one real,
//! live-captured webcam frame (not synthetic data).
//!
//! Run with `cargo run --release --example bench_luma -p nitwit-daemon`.

use std::hint::black_box;
use std::time::Instant;

use v4l::buffer::Type;
use v4l::io::mmap::Stream as MmapStream;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture;
use v4l::{Device, FourCC};

const ITERS: u32 = 20_000;

fn main() -> anyhow::Result<()> {
    let dev = Device::new(0)?;
    let mut fmt = dev.format()?;
    fmt.fourcc = FourCC::new(b"YUYV");
    fmt.width = 640;
    fmt.height = 480;
    dev.set_format(&fmt)?;
    let mut stream = MmapStream::with_buffers(&dev, Type::VideoCapture, 4)?;
    let (frame, _meta) = stream.next()?;
    let frame = frame.to_vec(); // own it, so timing loops don't also pay for re-capturing
    println!("captured one real frame: {} bytes", frame.len());

    let has_avx2 = is_x86_feature_detected!("avx2");
    println!("AVX2 available on this CPU: {has_avx2}");

    let (scalar_ns, scalar_sum) = time(ITERS, || nitwit_daemon::webcam::sum_y_samples_scalar(black_box(&frame)));
    println!("scalar:  {scalar_ns:>8.1} ns/frame   (sum={scalar_sum})");

    if has_avx2 {
        let (simd_ns, simd_sum) = time(ITERS, || nitwit_daemon::webcam::sum_y_samples_simd(black_box(&frame)));
        println!("avx2:    {simd_ns:>8.1} ns/frame   (sum={simd_sum})");
        assert_eq!(scalar_sum, simd_sum, "scalar and AVX2 disagree!");
        println!("speedup: {:.2}x", scalar_ns / simd_ns);
    }

    Ok(())
}

fn time(iters: u32, mut f: impl FnMut() -> u64) -> (f64, u64) {
    // Warm up (page faults, branch predictor, etc.) before the timed run.
    let mut last = 0;
    for _ in 0..iters / 10 {
        last = f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        last = f();
    }
    let elapsed = start.elapsed();
    (elapsed.as_nanos() as f64 / iters as f64, last)
}
