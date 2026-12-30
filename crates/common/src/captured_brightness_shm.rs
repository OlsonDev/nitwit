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

use crate::{Source, Thumb};

/// The most thumbnails per source the app can ask for.
pub const MAX_THUMBS: usize = 32;
pub const MAX_THUMB_DIM: u32 = 160;
/// Room for a full-color (BGRA) thumbnail; gray ones leave most of it untouched.
const MAX_THUMB_BYTES: usize = (MAX_THUMB_DIM * MAX_THUMB_DIM) as usize * 4;
/// The largest hover preview, per side; the daemon fits within what's asked.
pub const MAX_PREVIEW: (u32, u32) = (1920, 1200);
const MAX_PREVIEW_BYTES: usize = (MAX_PREVIEW.0 * MAX_PREVIEW.1) as usize * 4;
/// Set in the request word when the first thumbnail should be in color.
const COLOR_FLAG: u32 = 1 << 16;

#[repr(C)]
struct ThumbSlot {
    width: u32,
    height: u32,
    color: u32,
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
    /// The app's request: a bit per source wanting a preview, and the size
    /// to fit them within.
    preview_wanted: AtomicU32,
    preview_max_width: AtomicU32,
    preview_max_height: AtomicU32,
    /// The daemon's answer, in [`Source`] order; zero width for none.
    previews: [PreviewSlot; 2],
}

#[repr(C)]
struct PreviewSlot {
    width: u32,
    height: u32,
    color: u32,
    pixels: [u8; MAX_PREVIEW_BYTES],
}

fn preview_index(source: Source) -> usize {
    match source {
        Source::Webcam => 0,
        Source::Screen => 1,
    }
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

    /// Read by the daemon: how many thumbnails per source the app window is
    /// asking for right now (0 if it isn't watching), and whether the first
    /// of each should be in color.
    pub fn requested_thumbnails(&self) -> (usize, bool) {
        let word = self
            .captured_brightness_requested_atomic()
            .load(Ordering::Relaxed);
        let count = (word & (COLOR_FLAG - 1)) as usize;
        (count.min(MAX_THUMBS), word & COLOR_FLAG != 0)
    }

    /// Set by the app window: tells the daemon whether to bother computing the
    /// extra webcam/GPU captured-brightness data, how many thumbnails to make
    /// of it, and whether the first is in color. Ask for 0 when the app window
    /// closes (or no longer wants to show it) so the daemon goes back to its
    /// cheap production-only path.
    pub fn request_thumbnails(&self, count: usize, color: bool) {
        let word = count.min(MAX_THUMBS) as u32 | if color { COLOR_FLAG } else { 0 };
        self.captured_brightness_requested_atomic()
            .store(word, Ordering::Relaxed);
    }

    /// Read by the daemon: for each source, in [`Source`] order, the size to
    /// fit a large preview within if the app window wants one.
    pub fn requested_previews(&self) -> [Option<(u32, u32)>; 2] {
        // SAFETY: atomics inside the live mapping.
        let (wanted, width, height) = unsafe {
            let ptr = self.ptr();
            (
                (*addr_of!((*ptr).preview_wanted)).load(Ordering::Acquire),
                (*addr_of!((*ptr).preview_max_width)).load(Ordering::Relaxed),
                (*addr_of!((*ptr).preview_max_height)).load(Ordering::Relaxed),
            )
        };
        let max = (width.min(MAX_PREVIEW.0), height.min(MAX_PREVIEW.1));
        [Source::Webcam, Source::Screen].map(|source| {
            let asked = wanted & (1 << preview_index(source)) != 0;
            (asked && max.0 > 0 && max.1 > 0).then_some(max)
        })
    }

    /// Set by the app window: which sources to make large previews of, in
    /// [`Source`] order, and the size to fit them within.
    pub fn request_previews(&self, sources: [bool; 2], (width, height): (u32, u32)) {
        let wanted = u32::from(sources[0]) | u32::from(sources[1]) << 1;
        // SAFETY: atomics inside the live mapping.
        unsafe {
            let ptr = self.ptr();
            (*addr_of!((*ptr).preview_max_width)).store(width, Ordering::Relaxed);
            (*addr_of!((*ptr).preview_max_height)).store(height, Ordering::Relaxed);
            (*addr_of!((*ptr).preview_wanted)).store(wanted, Ordering::Release);
        }
    }

    /// Changes with every snapshot written.
    pub fn sequence(&self) -> u64 {
        self.seq().load(Ordering::Acquire)
    }

    /// Reader side (the app window): a source's latest preview.
    pub fn read_preview(&self, source: Source) -> Option<Thumb> {
        loop {
            let before = self.seq().load(Ordering::Acquire);
            if before % 2 != 0 {
                std::thread::yield_now();
                continue;
            }
            // SAFETY: inside the live mapping; a torn read is retried below.
            let preview = unsafe {
                let slot = addr_of!((*self.ptr()).previews[preview_index(source)]);
                let width = std::ptr::read_volatile(addr_of!((*slot).width));
                let height = std::ptr::read_volatile(addr_of!((*slot).height));
                let color = std::ptr::read_volatile(addr_of!((*slot).color)) != 0;
                let len = (width as usize * height as usize * Thumb::bytes_per_pixel(color))
                    .min(MAX_PREVIEW_BYTES);
                let mut pixels = vec![0u8; len];
                let src = addr_of!((*slot).pixels) as *const u8;
                std::ptr::copy_nonoverlapping(src, pixels.as_mut_ptr(), len);
                (len > 0).then_some(Thumb { width, height, color, pixels })
            };
            if self.seq().load(Ordering::Acquire) == before {
                return preview;
            }
        }
    }

    /// Writer side (the daemon): publishes a fresh snapshot.
    pub fn write_snapshot(
        &self,
        webcam_luma: f64,
        webcam_thumbs: &[Thumb],
        screen_luma: f64,
        screen_thumbs: &[Thumb],
        previews: [Option<&Thumb>; 2],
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
        for (index, preview) in previews.into_iter().enumerate() {
            // SAFETY: inside the live mapping, and only the daemon writes these.
            unsafe {
                let slot = addr_of_mut!((*ptr).previews[index]);
                let (width, height, color) =
                    preview.map_or((0, 0, false), |t| (t.width, t.height, t.color));
                std::ptr::write_volatile(addr_of_mut!((*slot).width), width);
                std::ptr::write_volatile(addr_of_mut!((*slot).height), height);
                std::ptr::write_volatile(addr_of_mut!((*slot).color), u32::from(color));
                if let Some(thumb) = preview {
                    let len = thumb.pixels.len().min(MAX_PREVIEW_BYTES);
                    let dst = addr_of_mut!((*slot).pixels) as *mut u8;
                    std::ptr::copy_nonoverlapping(thumb.pixels.as_ptr(), dst, len);
                }
            }
        }
        seq.fetch_add(1, Ordering::AcqRel); // back to even: stable again
    }

    /// Reader side (the app window): the latest `(webcam_luma, webcam_thumbs,
    /// screen_luma, screen_thumbs)`, retrying if a write landed mid-read.
    pub fn read_snapshot(&self) -> (f64, Vec<Thumb>, f64, Vec<Thumb>) {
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

unsafe fn write_slots(slots_ptr: *mut [ThumbSlot; MAX_THUMBS], thumbs: &[Thumb]) {
    for (i, thumb) in thumbs.iter().take(MAX_THUMBS).enumerate() {
        let slot_ptr = (slots_ptr as *mut ThumbSlot).add(i);
        let w = thumb.width.min(MAX_THUMB_DIM);
        let h = thumb.height.min(MAX_THUMB_DIM);
        std::ptr::write_volatile(addr_of_mut!((*slot_ptr).width), w);
        std::ptr::write_volatile(addr_of_mut!((*slot_ptr).height), h);
        std::ptr::write_volatile(addr_of_mut!((*slot_ptr).color), u32::from(thumb.color));
        let n = ((w * h) as usize * Thumb::bytes_per_pixel(thumb.color))
            .min(thumb.pixels.len())
            .min(MAX_THUMB_BYTES);
        let dst = addr_of_mut!((*slot_ptr).pixels) as *mut u8;
        std::ptr::copy_nonoverlapping(thumb.pixels.as_ptr(), dst, n);
    }
}

unsafe fn read_slots(slots_ptr: *const [ThumbSlot; MAX_THUMBS], count: usize) -> Vec<Thumb> {
    (0..count.min(MAX_THUMBS))
        .map(|i| {
            let slot_ptr = (slots_ptr as *const ThumbSlot).add(i);
            let width = std::ptr::read_volatile(addr_of!((*slot_ptr).width));
            let height = std::ptr::read_volatile(addr_of!((*slot_ptr).height));
            let color = std::ptr::read_volatile(addr_of!((*slot_ptr).color)) != 0;
            let n = ((width * height) as usize * Thumb::bytes_per_pixel(color))
                .min(MAX_THUMB_BYTES);
            let mut pixels = vec![0u8; n];
            let src = addr_of!((*slot_ptr).pixels) as *const u8;
            std::ptr::copy_nonoverlapping(src, pixels.as_mut_ptr(), n);
            Thumb {
                width,
                height,
                color,
                pixels,
            }
        })
        .collect()
}
