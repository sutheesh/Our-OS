//! ELF64 loader and user address space builder.
//!
//! Loads a separately-compiled, statically-linked user ELF into a fresh user
//! address space and drops into ring 3 to run it. The address space is a new
//! PML4 whose higher-half entries are copied from the kernel (so the kernel and
//! HHDM stay mapped while user code runs and while its syscalls execute); its
//! lower half is filled in here with user-accessible pages for each `PT_LOAD`
//! segment plus a stack.
//!
//! The user ELF arrives as a Limine module (a `&[u8]` in HHDM memory). We copy
//! its contents into freshly allocated frames, so the module memory can be
//! reclaimed afterwards.

use crate::frame_allocator;
use crate::paging;

const PAGE_SIZE: usize = 4096;

/// User stack: grows down from 2 GiB, four pages.
const USER_STACK_TOP: usize = 0x0000_0000_8000_0000;
const USER_STACK_PAGES: usize = 4;

// ── ELF64 constants ───────────────────────────────────────────────────────────

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 0x3E;
const PT_LOAD: u32 = 1;

/// A loaded, ready-to-run user program: an entry point and initial stack
/// pointer, both in the address space rooted at `cr3`.
pub(crate) struct LoadedProgram {
    pub(crate) entry: u64,
    pub(crate) stack_top: u64,
    pub(crate) cr3: usize,
}

// ── Little-endian reads ───────────────────────────────────────────────────────

fn read_u16(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

fn read_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

fn read_u64(bytes: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
        bytes[off + 4],
        bytes[off + 5],
        bytes[off + 6],
        bytes[off + 7],
    ])
}

// ── Loader ────────────────────────────────────────────────────────────────────

/// Parse and load an ELF64 image into a fresh user address space. The caller
/// (the scheduler, in `process.rs`) is responsible for actually running it.
pub(crate) fn load_elf(bytes: &[u8]) -> Result<LoadedProgram, &'static str> {
    // Validate the ELF header.
    if bytes.len() < 64 {
        return Err("ELF too short");
    }
    if bytes[0..4] != ELF_MAGIC {
        return Err("bad ELF magic");
    }
    if bytes[4] != ELFCLASS64 {
        return Err("not 64-bit");
    }
    if bytes[5] != ELFDATA2LSB {
        return Err("not little-endian");
    }
    if read_u16(bytes, 16) != ET_EXEC {
        return Err("not an executable");
    }
    if read_u16(bytes, 18) != EM_X86_64 {
        return Err("not x86-64");
    }

    let entry = read_u64(bytes, 24);
    let phoff = read_u64(bytes, 32) as usize;
    let phentsize = read_u16(bytes, 54) as usize;
    let phnum = read_u16(bytes, 56) as usize;

    // Fresh user address space: kernel higher half copied, lower half empty.
    let cr3 = paging::new_user_pml4();

    // Map and populate each PT_LOAD segment.
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        if ph + 56 > bytes.len() {
            return Err("program header out of bounds");
        }
        if read_u32(bytes, ph) != PT_LOAD {
            continue;
        }
        let p_offset = read_u64(bytes, ph + 8) as usize;
        let p_vaddr = read_u64(bytes, ph + 16) as usize;
        let p_filesz = read_u64(bytes, ph + 32) as usize;
        let p_memsz = read_u64(bytes, ph + 40) as usize;
        if p_memsz == 0 {
            continue;
        }

        let vstart = p_vaddr & !(PAGE_SIZE - 1);
        let vend = (p_vaddr + p_memsz + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);

        for vaddr in (vstart..vend).step_by(PAGE_SIZE) {
            let frame = frame_allocator::alloc_frame().ok_or("out of frames")?;
            if !paging::map_user_page(cr3, vaddr, frame) {
                return Err("failed to map user page");
            }
            // SAFETY: `frame` is a freshly allocated frame, reachable via HHDM.
            let dst = frame_allocator::phys_to_virt(frame) as *mut u8;
            unsafe {
                core::ptr::write_bytes(dst, 0, PAGE_SIZE);
            }
            // Copy the file bytes that fall within this page; leave the rest
            // zeroed (BSS and padding).
            let file_vstart = vaddr.max(p_vaddr);
            let file_vend = (vaddr + PAGE_SIZE).min(p_vaddr + p_filesz);
            if file_vstart < file_vend {
                let file_off = p_offset + (file_vstart - p_vaddr);
                let dst_off = file_vstart - vaddr;
                let n = file_vend - file_vstart;
                // SAFETY: both ranges are in-bounds and non-overlapping.
                unsafe {
                    core::ptr::copy_nonoverlapping(bytes.as_ptr().add(file_off), dst.add(dst_off), n);
                }
            }
        }
    }

    // Map the user stack (grows down from USER_STACK_TOP).
    let stack_bottom = USER_STACK_TOP - USER_STACK_PAGES * PAGE_SIZE;
    for vaddr in (stack_bottom..USER_STACK_TOP).step_by(PAGE_SIZE) {
        let frame = frame_allocator::alloc_frame().ok_or("out of frames")?;
        if !paging::map_user_page(cr3, vaddr, frame) {
            return Err("failed to map stack page");
        }
        // SAFETY: freshly allocated frame, reachable via HHDM.
        unsafe {
            core::ptr::write_bytes(frame_allocator::phys_to_virt(frame) as *mut u8, 0, PAGE_SIZE);
        }
    }

    Ok(LoadedProgram {
        entry,
        stack_top: USER_STACK_TOP as u64,
        cr3,
    })
}
