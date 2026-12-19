//! Shared-memory region for the app window's captured-brightness view,
//! instead of a socket: a daemon writes a snapshot (both brightness sources'
//! current value + mip-chain thumbnails) into it, the app window reads it,
//! and the app window sets a flag in the *same* region asking the daemon to
//! actually bother computing the extra data — no connection/accept-loop
//! machinery needed on either side, just two processes looking at the same
//! bytes.
//!
//! Synchronized with a seqlock (a `seq` counter, even when stable, odd mid-
//! write) rather than a real mutex — a torn read just means one cosmetic
//! glitched frame, never a correctness problem, since nothing here drives
//! the actual brightness decision.

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::ptr::{addr_of, addr_of_mut};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use anyhow::{Context, Result};
use memmap2::MmapMut;

use crate::GrayThumb;

pub const MAX_THUMBS: usize = 5;
pub const MAX_THUMB_DIM: u32 = 160;
const MAX_THUMB_BYTES: usize = (MAX_THUMB_DIM * MAX_THUMB_DIM) as usize;

#[repr(C)]
struct ThumbSlot {
    width: u32,
    height: u32,
    pixels: [u8; MAX_THUMB_BYTES],
}

#[repr(C)]
struct Shared {
    seq: AtomicU64,
    captured_brightness_requested: AtomicU32,
    _pad: u32,
    webcam_luma_bits: u64,
    screen_luma_bits: u64,
    webcam_count: u32,
    screen_count: u32,
    webcam_slots: [ThumbSlot; MAX_THUMBS],
    screen_slots: [ThumbSlot; MAX_THUMBS],
}

/// One user session's captured-brightness region (`$XDG_RUNTIME_DIR`,
/// falling back to `/tmp`). Either the daemon or the app window may be the
/// one that first creates the backing file — a fresh file is zero-filled,
/// which is exactly this type's all-stable, all-empty, not-yet-requested
/// starting state.
pub fn shm_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    dir.join("nitwit-captured-brightness.shm")
}

pub struct CapturedBrightnessShm {
    mmap: MmapMut,
}

impl CapturedBrightnessShm {
    pub fn open() -> Result<Self> {
        let path = shm_path();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.set_len(std::mem::size_of::<Shared>() as u64)
            .context("sizing captured-brightness shared-memory file")?;
        let mmap = unsafe { MmapMut::map_mut(&file) }
            .context("mmap'ing captured-brightness shared memory")?;
        Ok(Self { mmap })
    }

    fn ptr(&self) -> *mut Shared {
        self.mmap.as_ptr() as *mut Shared
    }

    fn seq(&self) -> &AtomicU64 {
        unsafe { &*addr_of!((*self.ptr()).seq) }
    }

    fn captured_brightness_requested_atomic(&self) -> &AtomicU32 {
        unsafe { &*addr_of!((*self.ptr()).captured_brightness_requested) }
    }

    /// Read by the daemon: is the app window asking for data right now?
    pub fn captured_brightness_requested(&self) -> bool {
        self.captured_brightness_requested_atomic()
            .load(Ordering::Relaxed)
            != 0
    }

    /// Set by the app window: tells the daemon whether to bother computing
    /// the extra webcam/GPU captured-brightness data. Clear this when the
    /// app window closes (or no longer wants to show it) so the daemon goes
    /// back to its cheap production-only path.
    pub fn set_captured_brightness_requested(&self, requested: bool) {
        self.captured_brightness_requested_atomic()
            .store(requested as u32, Ordering::Relaxed);
    }

    /// Writer side (the daemon): publishes a fresh snapshot.
    pub fn write_snapshot(
        &self,
        webcam_luma: f64,
        webcam_thumbs: &[GrayThumb],
        screen_luma: f64,
        screen_thumbs: &[GrayThumb],
    ) {
        let ptr = self.ptr();
        let seq = self.seq();
        seq.fetch_add(1, Ordering::AcqRel); // now odd: a write is in progress
        unsafe {
            std::ptr::write_volatile(addr_of_mut!((*ptr).webcam_luma_bits), webcam_luma.to_bits());
            std::ptr::write_volatile(addr_of_mut!((*ptr).screen_luma_bits), screen_luma.to_bits());
            write_slots(addr_of_mut!((*ptr).webcam_slots), webcam_thumbs);
            write_slots(addr_of_mut!((*ptr).screen_slots), screen_thumbs);
            std::ptr::write_volatile(
                addr_of_mut!((*ptr).webcam_count),
                webcam_thumbs.len().min(MAX_THUMBS) as u32,
            );
            std::ptr::write_volatile(
                addr_of_mut!((*ptr).screen_count),
                screen_thumbs.len().min(MAX_THUMBS) as u32,
            );
        }
        seq.fetch_add(1, Ordering::AcqRel); // back to even: stable again
    }

    /// Reader side (the app window): the latest `(webcam_luma, webcam_thumbs,
    /// screen_luma, screen_thumbs)`, retrying if a write landed mid-read.
    pub fn read_snapshot(&self) -> (f64, Vec<GrayThumb>, f64, Vec<GrayThumb>) {
        loop {
            let seq = self.seq();
            let before = seq.load(Ordering::Acquire);
            if before % 2 != 0 {
                std::thread::yield_now();
                continue;
            }
            let ptr = self.ptr();
            let snapshot = unsafe {
                let webcam_luma =
                    f64::from_bits(std::ptr::read_volatile(addr_of!((*ptr).webcam_luma_bits)));
                let screen_luma =
                    f64::from_bits(std::ptr::read_volatile(addr_of!((*ptr).screen_luma_bits)));
                let webcam_count = std::ptr::read_volatile(addr_of!((*ptr).webcam_count)) as usize;
                let screen_count = std::ptr::read_volatile(addr_of!((*ptr).screen_count)) as usize;
                let webcam_thumbs = read_slots(addr_of!((*ptr).webcam_slots), webcam_count);
                let screen_thumbs = read_slots(addr_of!((*ptr).screen_slots), screen_count);
                (webcam_luma, webcam_thumbs, screen_luma, screen_thumbs)
            };
            if seq.load(Ordering::Acquire) == before {
                return snapshot;
            }
        }
    }
}

unsafe fn write_slots(slots_ptr: *mut [ThumbSlot; MAX_THUMBS], thumbs: &[GrayThumb]) {
    for (i, thumb) in thumbs.iter().take(MAX_THUMBS).enumerate() {
        let slot_ptr = (slots_ptr as *mut ThumbSlot).add(i);
        let w = thumb.width.min(MAX_THUMB_DIM);
        let h = thumb.height.min(MAX_THUMB_DIM);
        std::ptr::write_volatile(addr_of_mut!((*slot_ptr).width), w);
        std::ptr::write_volatile(addr_of_mut!((*slot_ptr).height), h);
        let n = ((w * h) as usize)
            .min(thumb.pixels.len())
            .min(MAX_THUMB_BYTES);
        let dst = addr_of_mut!((*slot_ptr).pixels) as *mut u8;
        std::ptr::copy_nonoverlapping(thumb.pixels.as_ptr(), dst, n);
    }
}

unsafe fn read_slots(slots_ptr: *const [ThumbSlot; MAX_THUMBS], count: usize) -> Vec<GrayThumb> {
    (0..count.min(MAX_THUMBS))
        .map(|i| {
            let slot_ptr = (slots_ptr as *const ThumbSlot).add(i);
            let width = std::ptr::read_volatile(addr_of!((*slot_ptr).width));
            let height = std::ptr::read_volatile(addr_of!((*slot_ptr).height));
            let n = ((width * height) as usize).min(MAX_THUMB_BYTES);
            let mut pixels = vec![0u8; n];
            let src = addr_of!((*slot_ptr).pixels) as *const u8;
            std::ptr::copy_nonoverlapping(src, pixels.as_mut_ptr(), n);
            GrayThumb {
                width,
                height,
                pixels,
            }
        })
        .collect()
}
