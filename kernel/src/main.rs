#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

mod apic;
mod ata;
mod compositor;
mod css;
mod e1000;
mod fat;
mod font_atlas;
mod frame_allocator;
mod framebuffer;
mod gdt;
mod heap;
mod html;
mod interrupts;
mod keyboard;
mod mouse;
mod net;
mod paging;
mod pci;
mod port;
mod process;
mod ramfs;
mod rtc;
mod serial;
mod syscall;
mod task;
mod tls;
mod tls_crypto;
mod user;
mod vfs;
mod wallpapers;

// Linker-provided kernel image bounds (see linker.ld).
extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

use limine::{RequestsEndMarker, RequestsStartMarker};

// ── Limine base revision ─────────────────────────────────────────────────────
// Informs Limine what revision of the protocol we support.
// Must be placed in .requests section and marked #[used].
#[used]
#[unsafe(link_section = ".requests")]
static BASE_REVISION: limine::BaseRevision = limine::BaseRevision::new();

// ── Request section markers ───────────────────────────────────────────────────
// These tell Limine where the request list starts and ends.
#[used]
#[unsafe(link_section = ".requests_start_marker")]
static _START: RequestsStartMarker = RequestsStartMarker::new();

#[used]
#[unsafe(link_section = ".requests_end_marker")]
static _END: RequestsEndMarker = RequestsEndMarker::new();

// ── Framebuffer request ───────────────────────────────────────────────────────
// Ask Limine to set up a linear framebuffer we can draw text into.
#[used]
#[unsafe(link_section = ".requests")]
static FRAMEBUFFER_REQUEST: limine::request::FramebufferRequest =
    limine::request::FramebufferRequest::new();

// ── Memory map request ────────────────────────────────────────────────────────
// Ask Limine for the physical memory layout (usable RAM, reserved ranges, ...).
#[used]
#[unsafe(link_section = ".requests")]
static MEMMAP_REQUEST: limine::request::MemmapRequest = limine::request::MemmapRequest::new();

// ── HHDM request ──────────────────────────────────────────────────────────────
// Ask Limine for the Higher Half Direct Map offset (virt = phys + offset).
#[used]
#[unsafe(link_section = ".requests")]
static HHDM_REQUEST: limine::request::HhdmRequest = limine::request::HhdmRequest::new();

// ── Executable address request ────────────────────────────────────────────────
// Ask Limine where it loaded the kernel (physical and virtual base).
#[used]
#[unsafe(link_section = ".requests")]
static EXEC_ADDR_REQUEST: limine::request::ExecutableAddressRequest =
    limine::request::ExecutableAddressRequest::new();

// ── Modules request ───────────────────────────────────────────────────────────
// Ask Limine for the modules it loaded (the ring-3 user program).
#[used]
#[unsafe(link_section = ".requests")]
static MODULES_REQUEST: limine::request::ModulesRequest = limine::request::ModulesRequest::new();

// ── Kernel entry point ────────────────────────────────────────────────────────
/// Called by Limine after setting up paging and a GDT, and loading the kernel
/// in the higher half. Interrupts are disabled on entry. We are in 64-bit long mode.
#[unsafe(no_mangle)]
pub extern "C" fn kernel_main() -> ! {
    // Initialise serial output first so we can debug everything that follows.
    serial::init();

    // Make sure the bootloader revision we requested is supported.
    assert!(
        BASE_REVISION.is_supported(),
        "Limine base revision not supported"
    );

    // Point the framebuffer writer at the framebuffer Limine gave us. Logged
    // unconditionally (present or not) so a display that never shows anything
    // is diagnosable from the serial log instead of looking identical to a
    // hang — this is the one piece of the boot sequence we can't fully
    // control (VirtualBox's GOP/VBE negotiation for the Limine framebuffer
    // request happens before the kernel ever runs).
    match FRAMEBUFFER_REQUEST.response() {
        Some(response) => match response.framebuffers().first() {
            Some(fb) => {
                serial_println!(
                    "[boot] framebuffer: {}x{} @ {}bpp, pitch {}",
                    fb.width,
                    fb.height,
                    fb.bpp,
                    fb.pitch
                );
                framebuffer::init(fb);
                // Immediate feedback, drawn straight into framebuffer MMIO via
                // the plain text writer — no heap or back buffer needed, so
                // this appears within microseconds of the mode switch instead
                // of leaving the screen black through frame/heap/paging init.
                println!("Our OS");
                println!("Starting up...");
            }
            None => serial_println!("[boot] framebuffer response had no framebuffers"),
        },
        None => serial_println!("[boot] no framebuffer response from Limine"),
    }

    serial_println!("[serial] Hello, kernel!");
    serial_println!("[serial] Phase 0 + 1 milestone: boot successful.");

    // ── Phase 4: memory management ────────────────────────────────────────────
    let hhdm_offset = HHDM_REQUEST
        .response()
        .map(|r| r.offset)
        .expect("Limine did not provide an HHDM");
    let memmap = MEMMAP_REQUEST
        .response()
        .expect("Limine did not provide a memory map");

    frame_allocator::init(memmap.entries(), hhdm_offset);
    heap::init();
    framebuffer::init_backbuffer();

    // Show initial boot splash screen
    framebuffer::draw_boot_splash(15, "Initializing Physical Memory & Heap...");

    // Take over paging: build our own page tables and switch CR3 to them.
    let exec = EXEC_ADDR_REQUEST
        .response()
        .expect("Limine did not provide the executable address");
    let kernel_start = core::ptr::addr_of!(__kernel_start) as usize;
    let kernel_end = core::ptr::addr_of!(__kernel_end) as usize;
    paging::init(
        hhdm_offset,
        exec.physical_base,
        exec.virtual_base,
        kernel_end - kernel_start,
        memmap.entries(),
    );
    serial_println!("[paging] Running on our own page tables (CR3 switched).");

    framebuffer::draw_boot_splash(35, "Configuring Page Tables & Switching CR3...");

    // Demo: allocate and free physical frames.
    let _f1 = frame_allocator::alloc_frame().expect("frame 1");
    let f2 = frame_allocator::alloc_frame().expect("frame 2");
    let _f3 = frame_allocator::alloc_frame().expect("frame 3");
    frame_allocator::free_frame(f2);
    let f4 = frame_allocator::alloc_frame().expect("frame 4");
    assert!(f2 == f4, "frame reuse failed");

    // Demo: dynamic allocation via the heap (Box, Vec, String).
    let mut numbers: Vec<u32> = Vec::new();
    for i in 1..=10 {
        numbers.push(i * i);
    }
    let _greeting = String::from("Hello, heap!");
    let _boxed = Box::new(42u64);

    // Demo: map and unmap a frame on demand at a scratch virtual address.
    const SCRATCH: usize = 0xffff_ffff_9000_0000;
    let frame = frame_allocator::alloc_frame().expect("scratch frame");
    assert!(paging::map_page(SCRATCH, frame), "map_page failed");
    assert_eq!(paging::translate(SCRATCH), Some(frame));
    unsafe {
        core::ptr::write_volatile(SCRATCH as *mut u64, 0xDEAD_BEEF_CAFE_BABE);
        assert_eq!(core::ptr::read_volatile(SCRATCH as *mut u64), 0xDEAD_BEEF_CAFE_BABE);
    }
    assert!(paging::unmap_page(SCRATCH), "unmap_page failed");
    assert_eq!(paging::translate(SCRATCH), None);
    frame_allocator::free_frame(frame);

    // ── Phase 2/3: CPU tables and interrupts ──────────────────────────────────
    framebuffer::draw_boot_splash(55, "Configuring CPU Tables & Hardware Interrupts...");
    gdt::init();
    interrupts::init_idt();
    interrupts::init_pic();
    apic::disable();
    interrupts::init_pit(100);
    keyboard::init();
    syscall::init();
    interrupts::enable();

    // ── Phase 7: mount ramfs and run user program in ring 3 ───────────────────
    framebuffer::draw_boot_splash(75, "Mounting RamFS & Storage Drivers...");
    let modules = MODULES_REQUEST
        .response()
        .expect("Limine did not provide any modules");

    let initrd = modules
        .modules()
        .iter()
        .find(|m| m.path().ends_with("initrd"))
        .expect("initrd module not found");
    vfs::mount(Box::new(ramfs::RamFs::new(initrd.data())));

    let fat = fat::Fat::new(Box::new(ata::AtaDrive::primary()));
    if fat.is_valid() {
        vfs::mount(Box::new(fat));
        serial_println!("[vfs] FAT mounted (ATA PIO).");
    }

    // ── Phase 9: networking (e1000 + DHCP) ────────────────────────────────────
    // Blocking bring-up: probe the NIC and lease an IP before the desktop loop,
    // so the browser's network layer is ready the moment it's needed.
    net::init();

    framebuffer::draw_boot_splash(90, "Executing Userspace Display Server...");
    let user_elf = modules
        .modules()
        .iter()
        .find(|m| m.path().ends_with("user"))
        .expect("user module not found");
    // Launch two independent instances of the same program as separate,
    // preemptively-scheduled processes (own address space, own kernel stack
    // each) to demonstrate real timer-driven concurrency, not just sequential
    // execution. `process::run` blocks until both have exited.
    let data = user_elf.data();
    let exit_codes = process::run(&[data, data]);
    for (pid, code) in exit_codes.iter().enumerate() {
        serial_println!("[kernel] pid {} exited with code {}", pid, code);
    }

    // ── Phase 8: graphics & window manager ────────────────────────────────────
    framebuffer::draw_boot_splash(100, "Starting Windows 11 Desktop Environment...");
    mouse::init();
    compositor::init();

    // Main loop: route keyboard input to the focused window, process mouse
    // drags, redraw, then sleep until the next interrupt.
    //
    // This wakes on every interrupt, including the 100 Hz timer tick, which
    // has nothing to do with the screen — so `handle_key`/`handle_mouse`/
    // `tick_clock` (all cheap) run every time, but the expensive work is
    // gated behind two questions:
    //
    //   1. Has the *desktop* changed (`take_content_dirty` — a window, a
    //      click, text, the clock)? That needs a full `composite`, which
    //      always redraws the wallpaper (so, the whole screen) regardless of
    //      what specifically changed — `content_redraw_allowed` keeps that
    //      path capped at ~50 FPS.
    //   2. Otherwise, did *only the cursor move*? `redraw_cursor_only`
    //      touches a couple of ~12x16 regions instead of the whole screen,
    //      so it's cheap enough to run at the PIT's full 100 Hz resolution —
    //      `cursor_redraw_allowed` doesn't add any extra throttling on top.
    loop {
        while let Some(byte) = keyboard::pop_byte() {
            compositor::handle_key(byte);
        }
        compositor::handle_mouse();
        compositor::tick_clock();
        // Composite anything pending *before* a deferred browser fetch starts
        // spinning (so "Loading…" is visible), then kick off any such fetch.
        compositor::poll_ui();
        net::poll();
        // `content_redraw_allowed` is checked *before* `take_content_dirty`
        // deliberately: the latter consumes the flag, so checking the
        // throttle first means a content change that arrives while
        // throttled stays pending (flag still set) for the next allowed
        // tick, instead of being silently cleared and lost.
        if framebuffer::content_redraw_allowed() && compositor::take_content_dirty() {
            compositor::composite();
            framebuffer::flush();
        } else if compositor::cursor_moved() && framebuffer::cursor_redraw_allowed() {
            compositor::redraw_cursor_only();
            framebuffer::flush();
        }
        task::run_ready_tasks();
        interrupts::halt();
    }
}

// ── Panic handler ─────────────────────────────────────────────────────────────
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    serial_println!("[PANIC] {}", info);
    println!();
    println!("--- KERNEL PANIC ---");
    println!("{}", info);
    interrupts::halt_loop()
}
