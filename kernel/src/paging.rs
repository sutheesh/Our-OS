//! Page-table manager (x86-64 4-level paging).
//!
//! Builds our own page tables and loads them into CR3, taking over from the
//! page tables Limine set up. It reproduces the two mappings Limine gave us so
//! nothing breaks across the switch:
//!
//! 1. **Kernel image** — mapped at its higher-half virtual addresses
//!    (`0xffffffff80000000` + …) with 4 KiB pages.
//! 2. **Higher Half Direct Map (HHDM)** — the same physical regions Limine
//!    direct-maps are mapped at `hhdm_offset + phys`. Usable RAM (for the
//!    frame allocator), bootloader-reclaimable (our stack lives there), the
//!    kernel/modules, and the framebuffer. Aligned spans use 2 MiB huge pages.
//!
//! On top of that, [`map_page`] / [`unmap_page`] let the rest of the kernel
//! map and unmap individual 4 KiB frames on demand, and [`map_user_page`] /
//! [`new_user_pml4`] build the lower-half mappings for a user address space.
//!
//! # The USER flag propagates through every level
//!
//! A ring-3 access is only allowed if the U/S bit is set on *every* entry in
//! the walk (PML4, PDPT, PD, PT). The table-building helpers therefore take a
//! `flags` argument (the USER bit) and OR it into each intermediate entry, not
//! just the leaf. [`translate`] walks the tables to find the physical address
//! behind a virtual one.
//!
//! # Concurrency
//!
//! `map_page` / `unmap_page` mutate the tables through raw pointers and are
//! **not** yet SMP-safe. We run on a single CPU and interrupts never touch the
//! page tables, so this is fine for now; add a lock when SMP lands.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::frame_allocator;
use limine::memmap::{
    MEMMAP_ACPI_NVS, MEMMAP_ACPI_RECLAIMABLE, MEMMAP_BOOTLOADER_RECLAIMABLE,
    MEMMAP_EXECUTABLE_AND_MODULES, MEMMAP_FRAMEBUFFER, MEMMAP_MAPPED_RESERVED, MEMMAP_USABLE,
};

// ── Page-table entry flags ────────────────────────────────────────────────────

const PRESENT: u64 = 1 << 0;
const WRITABLE: u64 = 1 << 1;
/// "User-accessible": permits ring-3 access (must be set at every level).
const USER: u64 = 1 << 2;
/// "Page size" bit: set on a PD entry to make it a 2 MiB huge page.
const HUGE: u64 = 1 << 7;

/// Mask of the physical-address field in a page-table entry.
const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

const PAGE_SIZE: usize = 4096;
const HUGE_PAGE_SIZE: usize = 2 * 1024 * 1024;

/// Physical address of the active (kernel) PML4 root.
static PML4: AtomicU64 = AtomicU64::new(0);

// ── Address splitting ─────────────────────────────────────────────────────────

fn pml4_index(v: usize) -> usize {
    (v >> 39) & 0x1FF
}
fn pdpt_index(v: usize) -> usize {
    (v >> 30) & 0x1FF
}
fn pd_index(v: usize) -> usize {
    (v >> 21) & 0x1FF
}
fn pt_index(v: usize) -> usize {
    (v >> 12) & 0x1FF
}

/// View of a page table as 512 64-bit entries, via the HHDM.
fn table(phys: usize) -> *mut u64 {
    frame_allocator::phys_to_virt(phys) as *mut u64
}

/// Allocate a zeroed frame for use as a page table.
fn alloc_table() -> usize {
    let phys = frame_allocator::alloc_frame().expect("out of frames for page tables");
    // SAFETY: `phys` is a frame we just allocated, reachable through the HHDM.
    unsafe {
        core::ptr::write_bytes(table(phys), 0, 512);
    }
    phys
}

/// Invalidate the TLB entry for one 4 KiB virtual address.
fn invlpg(vaddr: usize) {
    unsafe {
        core::arch::asm!("invlpg [{}]", in(reg) vaddr, options(nostack));
    }
}

/// Return the next-level table for `index`. If the entry is absent and `create`
/// is true, allocate a zeroed table and link it. `flags` (e.g. `USER`) is OR'd
/// into the intermediate entries so ring-3 walks can pass this level.
unsafe fn next_table_or(
    parent: *mut u64,
    index: usize,
    create: bool,
    flags: u64,
) -> Option<*mut u64> {
    unsafe {
        let entry = *parent.add(index);
        if entry & PRESENT == 0 {
            if !create {
                return None;
            }
            let phys = alloc_table();
            *parent.add(index) = phys as u64 | PRESENT | WRITABLE | flags;
            Some(table(phys))
        } else {
            Some(table((entry & ADDR_MASK) as usize))
        }
    }
}

/// Walk to the PTE slot for a 4 KiB mapping at `vaddr`.
///
/// If the path goes through a 2 MiB huge page, it is split into 512 individual
/// 4 KiB entries first (so a single page can be mapped/unmapped independently).
/// Returns `None` only when `create` is false and part of the path is absent.
unsafe fn pte_for(
    pml4: *mut u64,
    vaddr: usize,
    create: bool,
    flags: u64,
) -> Option<*mut u64> {
    unsafe {
        let pdpt = next_table_or(pml4, pml4_index(vaddr), create, flags)?;
        let pd = next_table_or(pdpt, pdpt_index(vaddr), create, flags)?;
        let pd_slot = pd.add(pd_index(vaddr));
        let pd_entry = *pd_slot;

        if pd_entry & PRESENT == 0 {
            if !create {
                return None;
            }
            let pt = alloc_table();
            *pd_slot = pt as u64 | PRESENT | WRITABLE | flags;
            Some(table(pt).add(pt_index(vaddr)))
        } else if pd_entry & HUGE != 0 {
            // Split the 2 MiB huge page into 512 entries pointing into the same
            // 2 MiB physical span, then re-walk into the new page table.
            let base_phys = (pd_entry & ADDR_MASK) as usize;
            let entry_flags = pd_entry & (PRESENT | WRITABLE | USER);
            let pt = alloc_table();
            for i in 0..512 {
                *table(pt).add(i) = (base_phys + i * PAGE_SIZE) as u64 | entry_flags;
            }
            *pd_slot = pt as u64 | entry_flags;
            Some(table(pt).add(pt_index(vaddr)))
        } else {
            let pt = table((pd_entry & ADDR_MASK) as usize);
            Some(pt.add(pt_index(vaddr)))
        }
    }
}

/// Map one 4 KiB page. `flags` (e.g. `USER`) is applied to the leaf and any
/// intermediate tables created along the way.
unsafe fn map_4k(pml4: *mut u64, vaddr: usize, paddr: usize, flags: u64) {
    unsafe {
        let pdpt = next_table_or(pml4, pml4_index(vaddr), true, flags).unwrap();
        let pd = next_table_or(pdpt, pdpt_index(vaddr), true, flags).unwrap();
        let pt = next_table_or(pd, pd_index(vaddr), true, flags).unwrap();
        *pt.add(pt_index(vaddr)) = paddr as u64 | PRESENT | WRITABLE | flags;
    }
}

/// Map one 2 MiB huge page (PD level).
unsafe fn map_2m(pml4: *mut u64, vaddr: usize, paddr: usize, flags: u64) {
    unsafe {
        let pdpt = next_table_or(pml4, pml4_index(vaddr), true, flags).unwrap();
        let pd = next_table_or(pdpt, pdpt_index(vaddr), true, flags).unwrap();
        *pd.add(pd_index(vaddr)) = paddr as u64 | PRESENT | WRITABLE | HUGE | flags;
    }
}

/// Map `count` bytes of physical memory starting at `paddr` to virtual memory
/// starting at `vaddr`. Uses 2 MiB huge pages for the 2 MiB-aligned middle and
/// 4 KiB pages for any unaligned head/tail.
unsafe fn map_range(
    pml4: *mut u64,
    mut vaddr: usize,
    mut paddr: usize,
    mut count: usize,
    flags: u64,
) {
    unsafe {
        while count > 0 && (vaddr % HUGE_PAGE_SIZE != 0 || paddr % HUGE_PAGE_SIZE != 0) {
            map_4k(pml4, vaddr, paddr, flags);
            vaddr += PAGE_SIZE;
            paddr += PAGE_SIZE;
            count -= PAGE_SIZE;
        }
        while count >= HUGE_PAGE_SIZE {
            map_2m(pml4, vaddr, paddr, flags);
            vaddr += HUGE_PAGE_SIZE;
            paddr += HUGE_PAGE_SIZE;
            count -= HUGE_PAGE_SIZE;
        }
        while count > 0 {
            map_4k(pml4, vaddr, paddr, flags);
            vaddr += PAGE_SIZE;
            paddr += PAGE_SIZE;
            count -= PAGE_SIZE;
        }
    }
}

/// Whether a memory-map region of this type should be reachable via the HHDM.
fn hhdm_mapped(type_: u64) -> bool {
    matches!(
        type_,
        MEMMAP_USABLE
            | MEMMAP_ACPI_RECLAIMABLE
            | MEMMAP_ACPI_NVS
            | MEMMAP_BOOTLOADER_RECLAIMABLE
            | MEMMAP_EXECUTABLE_AND_MODULES
            | MEMMAP_FRAMEBUFFER
            | MEMMAP_MAPPED_RESERVED
    )
}

/// Build our own page tables and switch CR3 to them.
///
/// `kernel_phys_base`/`kernel_virt_base` come from Limine's executable-address
/// request; `kernel_size` is the linker's `__kernel_end - __kernel_start`.
pub fn init(
    hhdm_offset: u64,
    kernel_phys_base: u64,
    kernel_virt_base: u64,
    kernel_size: usize,
    memmap: &[&limine::memmap::Entry],
) {
    let pml4_phys = alloc_table();
    let pml4 = table(pml4_phys);
    PML4.store(pml4_phys as u64, Ordering::Relaxed);

    // 1. Kernel image: 4 KiB pages over [virt_base, virt_base + size).
    let vstart = kernel_virt_base as usize & !(PAGE_SIZE - 1);
    let vend = (kernel_virt_base as usize + kernel_size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let mut v = vstart;
    let mut p = kernel_phys_base as usize & !(PAGE_SIZE - 1);
    while v < vend {
        // SAFETY: building a fresh set of tables; no overlap with huge pages.
        unsafe { map_4k(pml4, v, p, 0) };
        v += PAGE_SIZE;
        p += PAGE_SIZE;
    }

    // 2. HHDM: direct-map the relevant physical regions.
    let hhdm = hhdm_offset as usize;
    for entry in memmap {
        if !hhdm_mapped(entry.type_) {
            continue;
        }
        let base = entry.base as usize;
        let length = entry.length as usize;
        // SAFETY: fresh tables.
        unsafe { map_range(pml4, hhdm + base, base, length, 0) };
    }

    // 3. Load the new root and drop Limine's page tables.
    // SAFETY: the new tables map the kernel image, the HHDM (and thus our
    // stack, which lives in bootloader-reclaimable memory), and the framebuffer.
    unsafe {
        core::arch::asm!("mov cr3, {}", in(reg) pml4_phys, options(nostack));
    }
}

// ── On-demand mapping API ─────────────────────────────────────────────────────

/// Map a single 4 KiB frame at `vaddr` (kernel, ring 0 only).
///
/// Returns `false` if the address is not 4 KiB aligned or a table frame could
/// not be allocated. Splits any huge page that covers `vaddr` first.
pub fn map_page(vaddr: usize, paddr: usize) -> bool {
    if vaddr % PAGE_SIZE != 0 || paddr % PAGE_SIZE != 0 {
        return false;
    }
    let pml4 = table(PML4.load(Ordering::Relaxed) as usize);
    // SAFETY: single CPU; tables are only mutated by this thread.
    unsafe {
        let Some(slot) = pte_for(pml4, vaddr, true, 0) else {
            return false;
        };
        *slot = paddr as u64 | PRESENT | WRITABLE;
    }
    true
}

/// Map a single user-accessible 4 KiB frame at `vaddr` in the page tables
/// rooted at `pml4` (a PML4 *physical* address).
///
/// Used by the ELF loader to populate a fresh user address space. The USER bit
/// is set on the leaf and every intermediate table, so ring 3 can reach it.
pub fn map_user_page(pml4: usize, vaddr: usize, paddr: usize) -> bool {
    if vaddr % PAGE_SIZE != 0 || paddr % PAGE_SIZE != 0 {
        return false;
    }
    let root = table(pml4);
    // SAFETY: single CPU; fresh tables only mutated by this thread.
    unsafe {
        map_4k(root, vaddr, paddr, USER);
    }
    true
}

/// Create a new PML4 for a user address space.
///
/// Allocates a fresh root and copies the kernel's higher-half entries (indices
/// 256..512: the kernel image and the HHDM) into it, so the kernel remains
/// mapped while the user program runs and while its syscalls execute. The lower
/// half starts empty; the ELF loader fills it in via [`map_user_page`].
/// Returns the new root's physical address.
pub fn new_user_pml4() -> usize {
    let kernel_pml4 = PML4.load(Ordering::Relaxed) as usize;
    let user_pml4 = alloc_table();
    // SAFETY: both roots are valid, HHDM-reachable page tables.
    unsafe {
        core::ptr::copy_nonoverlapping(
            table(kernel_pml4).add(256),
            table(user_pml4).add(256),
            256,
        );
    }
    user_pml4
}

// check program memory
pub fn user_range_mapped(vaddr: usize, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let cr3: usize;
    // SAFETY: only reads CR3.
    unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack)) };
    let root = table(cr3 & ADDR_MASK as usize);

    let first = vaddr & !(PAGE_SIZE - 1);
    // 4K pages only
    (first..vaddr + len).step_by(PAGE_SIZE).all(|page| unsafe {
        let need = PRESENT | USER;
        next_table_or(root, pml4_index(page), false, 0)
            .and_then(|pdpt| next_table_or(pdpt, pdpt_index(page), false, 0))
            .and_then(|pd| next_table_or(pd, pd_index(page), false, 0))
            .is_some_and(|pt| *pt.add(pt_index(page)) & need == need)
    })
}

/// Unmap the 4 KiB page at `vaddr`, flushing its TLB entry.
///
/// Returns `false` if the address is not 4 KiB aligned or was not mapped.
/// Splits any huge page that covers `vaddr` first.
pub fn unmap_page(vaddr: usize) -> bool {
    if vaddr % PAGE_SIZE != 0 {
        return false;
    }
    let pml4 = table(PML4.load(Ordering::Relaxed) as usize);
    // SAFETY: single CPU; tables are only mutated by this thread.
    unsafe {
        let Some(slot) = pte_for(pml4, vaddr, false, 0) else {
            return false;
        };
        if *slot & PRESENT == 0 {
            return false;
        }
        *slot = 0;
        invlpg(vaddr);
    }
    true
}

/// Resolve the physical address behind `vaddr`, or `None` if unmapped.
///
/// Handles both 4 KiB and 2 MiB mappings, and includes the in-page offset.
pub fn translate(vaddr: usize) -> Option<usize> {
    let pml4 = table(PML4.load(Ordering::Relaxed) as usize);
    // SAFETY: read-only walk; never creates tables.
    unsafe {
        let l4 = *pml4.add(pml4_index(vaddr));
        if l4 & PRESENT == 0 {
            return None;
        }
        let pdpt = table((l4 & ADDR_MASK) as usize);
        let l3 = *pdpt.add(pdpt_index(vaddr));
        if l3 & PRESENT == 0 {
            return None;
        }
        let pd = table((l3 & ADDR_MASK) as usize);
        let l2 = *pd.add(pd_index(vaddr));
        if l2 & PRESENT == 0 {
            return None;
        }
        if l2 & HUGE != 0 {
            return Some((l2 & ADDR_MASK) as usize + (vaddr & (HUGE_PAGE_SIZE - 1)));
        }
        let pt = table((l2 & ADDR_MASK) as usize);
        let l1 = *pt.add(pt_index(vaddr));
        if l1 & PRESENT == 0 {
            return None;
        }
        Some((l1 & ADDR_MASK) as usize + (vaddr & (PAGE_SIZE - 1)))
    }
}
