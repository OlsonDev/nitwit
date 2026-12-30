//! The daemon's most recent brightness readings in shared memory, so the app
//! window sees each one as it is taken instead of waiting for the next
//! on-disk block (see `log`), which can be a minute behind.
//!
//! A fixed ring of [`SLOTS`] readings plus a running count of how many have
//! ever been written. The writer fills a slot, then bumps the count; a
//! reader remembers the count it last saw and copies out everything newer.
//! If the writer ever laps a reader (it would take over an hour at one
//! reading per five seconds) the reader drops that batch rather than return
//! torn slots; the on-disk files still have it.

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::ptr::{addr_of, addr_of_mut};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use memmap2::MmapMut;

use crate::log::Sample;

pub const SLOTS: usize = 1024;

#[repr(C)]
#[derive(Clone, Copy)]
struct Slot {
    t_ms: i64,
    applied: u32,
    max: u32,
    ambient: u8,
    content: u8,
    target_pm: u16,
    cfg_min_pm: u16,
    cfg_max_pm: u16,
    cfg_bias_pm: u16,
    cfg_curve: [u8; 4],
    _pad: [u8; 2],
}

#[repr(C)]
struct Ring {
    /// How many readings have ever been written; reading `n` lives in slot
    /// `n % SLOTS`.
    count: AtomicU64,
    _pad: [u8; 56],
    slots: [Slot; SLOTS],
}

/// `$XDG_RUNTIME_DIR/nitwit-live-samples.shm` (falling back to `/tmp`).
pub fn path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    dir.join("nitwit-live-samples.shm")
}

pub struct LiveRing {
    mmap: MmapMut,
    /// Reader side: the count at the last [`poll`](Self::poll).
    seen: u64,
}

impl LiveRing {
    /// Opens (creating if needed) the ring; either process may be first. A
    /// new file is zero-filled, which is an empty ring.
    pub fn open() -> Result<Self> {
        let path = path();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.set_len(std::mem::size_of::<Ring>() as u64)
            .context("sizing the live-samples file")?;
        // SAFETY: the file is exactly the size of `Ring`, which is plain data
        // that is valid for any bit pattern.
        let mmap = unsafe { MmapMut::map_mut(&file) }.context("mapping the live-samples file")?;
        Ok(Self { mmap, seen: 0 })
    }

    fn ring(&self) -> *mut Ring {
        self.mmap.as_ptr() as *mut Ring
    }

    fn count(&self) -> &AtomicU64 {
        // SAFETY: points into the live mapping, which outlives `&self`.
        unsafe { &*addr_of!((*self.ring()).count) }
    }

    /// Writer side (the daemon): publishes one reading.
    pub fn push(&self, s: &Sample) {
        let n = self.count().load(Ordering::Relaxed);
        let slot = Slot {
            t_ms: s.t_ms,
            applied: s.applied,
            max: s.max,
            ambient: s.ambient,
            content: s.content,
            target_pm: s.target_pm,
            cfg_min_pm: s.cfg_min_pm,
            cfg_max_pm: s.cfg_max_pm,
            cfg_bias_pm: s.cfg_bias_pm,
            cfg_curve: s.cfg_curve,
            _pad: [0; 2],
        };
        // SAFETY: `n % SLOTS` is in bounds, and only the daemon writes.
        unsafe {
            let slots = addr_of_mut!((*self.ring()).slots) as *mut Slot;
            std::ptr::write_volatile(slots.add(n as usize % SLOTS), slot);
        }
        self.count().store(n + 1, Ordering::Release);
    }

    /// Reader side (the app window): the readings written since the last
    /// call, oldest first.
    pub fn poll(&mut self) -> Vec<Sample> {
        let head = self.count().load(Ordering::Acquire);
        if head < self.seen {
            // The file was recreated; start over.
            self.seen = 0;
        }
        // Leave a margin of slots the writer could be about to overwrite.
        let oldest = head.saturating_sub(SLOTS as u64 - 8);
        let start = self.seen.max(oldest);
        let mut out = Vec::with_capacity((head - start) as usize);
        for n in start..head {
            // SAFETY: in bounds; a torn copy is caught by the re-check below.
            let slot = unsafe {
                let slots = addr_of!((*self.ring()).slots) as *const Slot;
                std::ptr::read_volatile(slots.add(n as usize % SLOTS))
            };
            out.push(Sample {
                t_ms: slot.t_ms,
                ambient: slot.ambient,
                content: slot.content,
                target_pm: slot.target_pm,
                applied: slot.applied,
                max: slot.max,
                cfg_min_pm: slot.cfg_min_pm,
                cfg_max_pm: slot.cfg_max_pm,
                cfg_bias_pm: slot.cfg_bias_pm,
                cfg_curve: slot.cfg_curve,
            });
        }
        let after = self.count().load(Ordering::Acquire);
        self.seen = head;
        if after.saturating_sub(start) >= SLOTS as u64 - 4 {
            return Vec::new(); // lapped while copying
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(i: i64) -> Sample {
        Sample {
            t_ms: 1_000 + i,
            ambient: i as u8,
            content: 7,
            target_pm: 800,
            applied: 5_000,
            max: 10_000,
            cfg_min_pm: 500,
            cfg_max_pm: 1000,
            cfg_bias_pm: 900,
            cfg_curve: [33, 33, 67, 67],
        }
    }

    /// A ring over an anonymous mapping, so the test never touches the real
    /// runtime directory.
    fn anonymous() -> LiveRing {
        let mmap = MmapMut::map_anon(std::mem::size_of::<Ring>()).unwrap();
        LiveRing { mmap, seen: 0 }
    }

    #[test]
    fn readers_see_each_reading_once_in_order() {
        let mut ring = anonymous();
        assert!(ring.poll().is_empty());
        for i in 0..5 {
            ring.push(&sample(i));
        }
        assert_eq!(ring.poll(), (0..5).map(sample).collect::<Vec<_>>());
        assert!(ring.poll().is_empty());
        ring.push(&sample(5));
        assert_eq!(ring.poll(), vec![sample(5)]);
    }

    #[test]
    fn a_reader_that_falls_far_behind_gets_the_newest_readings() {
        let mut ring = anonymous();
        let total = SLOTS as i64 * 2 + 10;
        for i in 0..total {
            ring.push(&sample(i));
        }
        let got = ring.poll();
        assert!(!got.is_empty() && got.len() < SLOTS);
        assert_eq!(got.last().unwrap().t_ms, 1_000 + total - 1);
        assert!(got.windows(2).all(|w| w[1].t_ms == w[0].t_ms + 1));
    }
}
