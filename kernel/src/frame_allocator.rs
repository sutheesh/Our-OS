//! Physical frame allocator.
//!
//! Hands out 4 KiB physical frames from the memory map Limine provides.
//!
//! # Why not a free-list-in-every-frame?
//!
//! The obvious simple design threads a linked list through the free frames
//! themselves (write a "next" pointer into each one at boot). That's what
//! this file used to do, and it's fine on real hardware — but it means
//! *touching every single free frame in RAM during `init`*, and on a
//! hypervisor the first write to any guest physical page can force the host
//! to actually commit a real backing page for it. For a VM configured with
//! several GiB of RAM, that's millions of first-touches done serially in one
//! boot-time loop — observed in practice to stall boot under VirtualBox for
//! well over a minute (scaling with configured RAM), even though the same
//! boot was instant under QEMU/HVF with a small RAM configuration.
//!
//! Real kernels avoid this. Linux's own early-boot allocator ("memblock")
//! tracks free memory as a short list of address *ranges* instead of
//! touching every page; the OSDev wiki's Page Frame Allocation article and
//! the "Writing an OS in Rust" tutorial both describe/implement the same
//! idea for the same reason. This file does the equivalent: `init` just
//! records each usable memory-map region as a `(next, end)` range — no
//! per-frame writes at all, so it costs the same handful of iterations
//! whether the machine has 256 MiB or 256 GiB of RAM. `alloc_frame`
//! bump-allocates from those ranges, touching a frame for the first time
//! only the moment it's actually handed out; `free_frame` threads freed
//! frames onto an in-place linked list exactly as before (cheap, since that
//! frame has already been touched once by the time it's freed).
//!
//! All physical addresses are reached through the Higher Half Direct Map
//! (HHDM): `virt = hhdm_offset + phys`. Limine maps `Usable` regions there, so
//! every frame this allocator hands out is reachable at that offset.

use core::sync::atomic::{AtomicU64, Ordering};

use spin::Mutex;

/// Size of one frame (matches the HHDM page size Limine guarantees).
pub const FRAME_SIZE: usize = 4096;

/// Upper bound on how many `Usable` memory-map entries `init` can track.
/// Real memory maps from firmware/Limine are typically well under this (a
/// few dozen at most); if it's ever exceeded, the excess regions are simply
/// not offered to the allocator (safe — just leaves some RAM unused).
const MAX_REGIONS: usize = 64;

/// Higher Half Direct Map offset from Limine.
static HHDM_OFFSET: AtomicU64 = AtomicU64::new(0);

/// Number of free frames (tracked for diagnostics).
static FREE_COUNT: AtomicU64 = AtomicU64::new(0);

/// One usable memory-map region, not yet touched. `next` advances toward
/// `end` as frames are bump-allocated out of it.
#[derive(Clone, Copy)]
struct Region {
    next: usize,
    end: usize,
}

impl Region {
    const EMPTY: Region = Region { next: 0, end: 0 };
}

struct Allocator {
    regions: [Region; MAX_REGIONS],
    region_count: usize,
    /// Index of the region `alloc_frame` is currently bumping through.
    current: usize,
    /// Explicitly-freed frames, threaded in-place; checked before bumping a
    /// fresh region so freed memory gets reused first.
    free_list_head: Option<usize>,
}

static ALLOCATOR: Mutex<Allocator> = Mutex::new(Allocator {
    regions: [Region::EMPTY; MAX_REGIONS],
    region_count: 0,
    current: 0,
    free_list_head: None,
});

/// Round `addr` up to the next multiple of `FRAME_SIZE`.
fn align_up(addr: usize) -> usize {
    (addr + FRAME_SIZE - 1) & !(FRAME_SIZE - 1)
}

/// Record Limine's `Usable` memory-map regions as bump-allocation ranges.
/// Does not touch frame contents — see the module doc comment for why.
pub fn init(memmap: &[&limine::memmap::Entry], hhdm_offset: u64) {
    HHDM_OFFSET.store(hhdm_offset, Ordering::Relaxed);

    let mut alloc = ALLOCATOR.lock();
    let mut total = 0u64;

    for entry in memmap {
        if entry.type_ != limine::memmap::MEMMAP_USABLE {
            continue;
        }
        let mut start = align_up(entry.base as usize);
        let end = (entry.base + entry.length) as usize;
        // Skip frame 0: it's used as the free-list's "end of list" sentinel.
        if start == 0 {
            start = FRAME_SIZE;
        }
        if start >= end || alloc.region_count >= MAX_REGIONS {
            continue;
        }
        total += ((end - start) / FRAME_SIZE) as u64;
        let idx = alloc.region_count;
        alloc.regions[idx] = Region { next: start, end };
        alloc.region_count += 1;
    }

    FREE_COUNT.store(total, Ordering::Relaxed);
}

/// Read the `next` pointer stored inside a free frame.
unsafe fn read_next(frame: usize) -> usize {
    unsafe { *((HHDM_OFFSET.load(Ordering::Relaxed) as usize + frame) as *const usize) }
}

/// Write a `next` pointer into a free frame.
unsafe fn write_next(frame: usize, next: u64) {
    unsafe {
        *((HHDM_OFFSET.load(Ordering::Relaxed) as usize + frame) as *mut usize) = next as usize;
    }
}

/// Allocate one physical frame. Returns its physical address.
///
/// Prefers a previously-freed frame (reused via the in-place list) over
/// bump-allocating a fresh one, so alloc/free churn doesn't eat into
/// untouched regions any faster than necessary.
pub fn alloc_frame() -> Option<usize> {
    let mut alloc = ALLOCATOR.lock();

    if let Some(frame) = alloc.free_list_head {
        let next = unsafe { read_next(frame) };
        alloc.free_list_head = if next == 0 { None } else { Some(next) };
        FREE_COUNT.fetch_sub(1, Ordering::Relaxed);
        return Some(frame);
    }

    while alloc.current < alloc.region_count {
        let idx = alloc.current;
        let region = &mut alloc.regions[idx];
        if region.next < region.end {
            let frame = region.next;
            region.next += FRAME_SIZE;
            FREE_COUNT.fetch_sub(1, Ordering::Relaxed);
            return Some(frame);
        }
        alloc.current += 1;
    }

    None
}

/// Return a frame to the free list.
pub fn free_frame(phys: usize) {
    debug_assert!(phys != 0 && phys % FRAME_SIZE == 0);
    let mut alloc = ALLOCATOR.lock();
    unsafe {
        write_next(phys, alloc.free_list_head.unwrap_or(0) as u64);
    }
    alloc.free_list_head = Some(phys);
    FREE_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Number of frames currently free.
#[allow(dead_code)] // kept as a diagnostics helper
pub fn free_count() -> u64 {
    FREE_COUNT.load(Ordering::Relaxed)
}

/// Convert a physical address to its HHDM virtual address.
/// (Used by later phases, e.g. paging and userspace mappings.)
#[allow(dead_code)]
pub fn phys_to_virt(phys: usize) -> usize {
    HHDM_OFFSET.load(Ordering::Relaxed) as usize + phys
}
