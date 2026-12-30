//! Interrupt Descriptor Table (IDT), CPU exception handlers, PIC remapping,
//! and the PIT (Programmable Interval Timer).
//!
//! After `init_idt` + `init_pic` + `init_pit`, calling [`enable`] starts the
//! timer firing at the configured rate; each tick increments [`ticks`].

use core::mem::size_of;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::gdt::{CODE_SELECTOR, DOUBLE_FAULT_IST_INDEX};
use crate::port;
use crate::{println, serial_println};

/// The stack frame the CPU pushes on entry to an interrupt handler.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct InterruptStackFrame {
    pub instruction_pointer: u64,
    pub code_segment: u64,
    pub cpu_flags: u64,
    pub stack_pointer: u64,
    pub stack_segment: u64,
}

// ── IDT ───────────────────────────────────────────────────────────────────────

const IDT_ENTRIES: usize = 256;

/// A single 16-byte IDT entry (64-bit interrupt gate).
#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    zero: u32,
}

impl IdtEntry {
    const fn missing() -> Self {
        IdtEntry {
            offset_low: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_high: 0,
            zero: 0,
        }
    }

    fn set(&mut self, handler: u64, selector: u16, ist: u8) {
        self.offset_low = handler as u16;
        self.offset_mid = (handler >> 16) as u16;
        self.offset_high = (handler >> 32) as u32;
        self.selector = selector;
        self.ist = ist;
        self.type_attr = 0x8E; // present, DPL 0, 64-bit interrupt gate
        self.zero = 0;
    }
}

#[repr(C, align(16))]
struct InterruptDescriptorTable {
    entries: [IdtEntry; IDT_ENTRIES],
}

impl InterruptDescriptorTable {
    const fn new() -> Self {
        InterruptDescriptorTable {
            entries: [IdtEntry::missing(); IDT_ENTRIES],
        }
    }
}

static mut IDT: InterruptDescriptorTable = InterruptDescriptorTable::new();

#[repr(C, packed)]
struct IdtDescriptor {
    limit: u16,
    base: u64,
}

// ── PIC (8259) ports ──────────────────────────────────────────────────────────

const PIC1_COMMAND: u16 = 0x20;
const PIC1_DATA: u16 = 0x21;
const PIC2_COMMAND: u16 = 0xA0;
const PIC2_DATA: u16 = 0xA1;

// ── PIT (8253/8254) ports ─────────────────────────────────────────────────────

const PIT_CHANNEL0: u16 = 0x40;
const PIT_COMMAND: u16 = 0x43;
const PIT_BASE_FREQUENCY: u32 = 1_193_182;

// ── Timer tick counter ────────────────────────────────────────────────────────

static TICKS: AtomicU64 = AtomicU64::new(0);

/// Number of timer interrupts received since boot.
/// (Used by the async executor's `Sleep` future.)
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

// ── Initialisation ────────────────────────────────────────────────────────────

/// Fill the IDT with default handlers, override the exceptions we care about,
/// and load it with `lidt`.
pub fn init_idt() {
    unsafe {
        let idt = &mut *core::ptr::addr_of_mut!(IDT);
        for entry in idt.entries.iter_mut() {
            entry.set(default_handler as *const () as u64, CODE_SELECTOR, 0);
        }

        // Exceptions that push an error code need the error-code ABI.
        for vector in [8u8, 10, 11, 12, 13, 14, 17, 21, 29, 30] {
            idt.entries[vector as usize].set(default_handler_with_err as *const () as u64, CODE_SELECTOR, 0);
        }

        // Specific handlers.
        idt.entries[0x00].set(divide_error_handler as *const () as u64, CODE_SELECTOR, 0);
        idt.entries[0x03].set(breakpoint_handler as *const () as u64, CODE_SELECTOR, 0);
        idt.entries[0x08].set(
            double_fault_handler as *const () as u64,
            CODE_SELECTOR,
            DOUBLE_FAULT_IST_INDEX as u8,
        );
        idt.entries[0x0E].set(page_fault_handler as *const () as u64, CODE_SELECTOR, 0);
        idt.entries[0x20].set(crate::process::timer_isr as *const () as u64, CODE_SELECTOR, 0);
        idt.entries[0x21].set(keyboard_handler as *const () as u64, CODE_SELECTOR, 0);
        idt.entries[0x2C].set(mouse_handler as *const () as u64, CODE_SELECTOR, 0); // IRQ12

        let desc = IdtDescriptor {
            limit: (size_of::<InterruptDescriptorTable>() - 1) as u16,
            base: core::ptr::addr_of!(IDT) as u64,
        };
        core::arch::asm!("lidt [{}]", in(reg) &desc, options(nostack));
    }
}

/// Remap the 8259 PIC so hardware IRQs (0..15) land at vectors 0x20..0x2F
/// instead of colliding with CPU exceptions, then mask everything but the timer.
pub fn init_pic() {
    unsafe {
        // ICW1: begin the 4-word init sequence.
        port::outb(PIC1_COMMAND, 0x11);
        io_wait();
        port::outb(PIC2_COMMAND, 0x11);
        io_wait();
        // ICW2: vector offsets.
        port::outb(PIC1_DATA, 0x20); // master: IRQ0..7 -> 0x20..0x27
        io_wait();
        port::outb(PIC2_DATA, 0x28); // slave: IRQ8..15 -> 0x28..0x2F
        io_wait();
        // ICW3: slave is wired to master IRQ2.
        port::outb(PIC1_DATA, 0x04);
        io_wait();
        port::outb(PIC2_DATA, 0x02);
        io_wait();
        // ICW4: 8086/88 (EOI) mode.
        port::outb(PIC1_DATA, 0x01);
        io_wait();
        port::outb(PIC2_DATA, 0x01);
        io_wait();
        // Mask all IRQs except the timer (IRQ0), keyboard (IRQ1), and the
        // slave cascade (IRQ2, which carries the mouse's IRQ12).
        port::outb(PIC1_DATA, 0xF8);
        // Slave: unmask IRQ4 (the PS/2 mouse, delivered as IRQ12).
        port::outb(PIC2_DATA, 0xEF);
    }
}

/// Program PIT channel 0 to fire at `frequency_hz` (square wave).
pub fn init_pit(frequency_hz: u32) {
    let divisor = PIT_BASE_FREQUENCY / frequency_hz;
    unsafe {
        // Channel 0, lobyte/hibyte access, mode 3 (square wave), binary.
        port::outb(PIT_COMMAND, 0x36);
        port::outb(PIT_CHANNEL0, (divisor & 0xFF) as u8);
        port::outb(PIT_CHANNEL0, ((divisor >> 8) & 0xFF) as u8);
    }
}

/// Small delay used between PIC init words.
unsafe fn io_wait() {
    port::outb(0x80, 0);
}

// ── Polling delay (usable before the IDT/PIC/`sti` are set up) ───────────────
//
// `ticks()` only advances via the timer interrupt, so it can't pace anything
// that runs before interrupts are enabled — notably the early boot-splash
// steps, which draw before the heap exists and therefore long before
// `keyboard`/`task` (both heap-dependent) make it safe to `sti`. This is a
// self-contained alternative: it reprograms PIT channel 0 into one-shot mode
// and polls its live countdown directly via I/O, with no dependency on the
// IDT, the PIC, or the interrupt flag. It's a real hardware clock, so unlike
// a CPU-cycle spin loop it paces the same wall-clock duration regardless of
// host speed — TCG emulation, hardware-virtualized (HVF/VT-x/AMD-V), or bare
// metal.
//
// Leaves channel 0 in one-shot mode; callers that need the periodic 100 Hz
// tick afterwards must call [`init_pit`] again once interrupts are ready —
// `kernel_main` already does, later in boot.

/// Longest single one-shot chunk: `0xFFFF` counts at the PIT's ~1.193 MHz
/// base frequency, comfortably under 60 ms.
const MAX_POLL_CHUNK_MS: u32 = 50;

/// Latch and read PIT channel 0's live countdown value without disturbing it.
fn read_pit_count() -> u16 {
    unsafe {
        port::outb(PIT_COMMAND, 0x00); // latch command, channel 0
        let lo = port::inb(PIT_CHANNEL0) as u16;
        let hi = port::inb(PIT_CHANNEL0) as u16;
        (hi << 8) | lo
    }
}

/// Busy-wait roughly `ms` milliseconds on the real PIT clock.
///
/// Restores channel 0 to the kernel's normal periodic 100 Hz mode before
/// returning. Without this, the *last* call in boot (from the final splash
/// step) would leave channel 0 stuck in one-shot mode forever: it fires once
/// more and then never again, silently freezing `ticks()` — and with it,
/// anything gated on elapsed time, including the main loop's own redraw
/// throttle (`framebuffer::redraw_allowed`). That's a real bug this once
/// shipped with: the desktop rendered fine but the main loop never got
/// permission to flush it, so the boot splash just stayed on screen forever.
pub fn poll_delay_ms(mut ms: u32) {
    while ms > 0 {
        let chunk = ms.min(MAX_POLL_CHUNK_MS);
        poll_delay_chunk_ms(chunk);
        ms -= chunk;
    }
    init_pit(100);
}

/// One one-shot countdown of at most [`MAX_POLL_CHUNK_MS`].
fn poll_delay_chunk_ms(ms: u32) {
    let ticks = ((PIT_BASE_FREQUENCY as u64) * ms as u64 / 1000).clamp(1, 0xFFFF) as u16;
    unsafe {
        // Channel 0, lobyte/hibyte access, mode 0 (interrupt on terminal
        // count — a plain one-shot down-counter), binary.
        port::outb(PIT_COMMAND, 0x30);
        port::outb(PIT_CHANNEL0, (ticks & 0xFF) as u8);
        port::outb(PIT_CHANNEL0, ((ticks >> 8) & 0xFF) as u8);
    }

    // Mode 0 counts down once and, on reaching 0, wraps to 0xFFFF and keeps
    // going rather than reloading — so "terminal count reached" shows up as
    // the first *increase* between successive reads, not a specific value.
    let mut last = read_pit_count();
    loop {
        let now = read_pit_count();
        if now > last {
            break;
        }
        last = now;
    }
}

// ── Interrupt state ───────────────────────────────────────────────────────────

/// Enable maskable interrupts (`sti`).
pub fn enable() {
    unsafe { core::arch::asm!("sti", options(nomem, nostack)) };
}

/// Halt until the next interrupt (`hlt`).
pub fn halt() {
    unsafe { core::arch::asm!("hlt", options(nomem, nostack)) };
}

/// Halt forever.
pub fn halt_loop() -> ! {
    loop {
        halt();
    }
}

// ── Handlers ──────────────────────────────────────────────────────────────────

/// Read the faulting address from CR2.
fn cr2() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!("mov {}, cr2", out(reg) value, options(nomem, nostack));
    }
    value
}

/// Send an end-of-interrupt to the master PIC.
pub fn send_eoi() {
    unsafe {
        port::outb(PIC1_COMMAND, 0x20);
    }
}

/// Advance the tick counter and wake any async sleepers whose deadline has
/// passed. Split out of the old `timer_handler` so [`crate::process::timer_isr`]
/// — a fully naked ISR that owns its own register save/restore — can call it
/// as a plain Rust function.
pub fn tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
    crate::task::wake_due_sleepers();
}

// end crashed program
fn kill_if_user(frame: &InterruptStackFrame) {
    if frame.code_segment & 3 != 3 {
        return;
    }
    // DO NOT REMOVE
    unsafe { core::arch::asm!("swapgs", options(nostack)) };
    crate::process::exit_current(crate::process::CRASH_EXIT_CODE)
}

extern "x86-interrupt" fn divide_error_handler(frame: InterruptStackFrame) {
    serial_println!("[exception] Divide error at {:#x}", frame.instruction_pointer);
    println!("[exception] Divide error");
    kill_if_user(&frame);
    halt_loop();
}

extern "x86-interrupt" fn breakpoint_handler(frame: InterruptStackFrame) {
    serial_println!("[exception] Breakpoint at {:#x}", frame.instruction_pointer);
    println!("[exception] Breakpoint at {:#x}", frame.instruction_pointer);
    // Return so the interrupted code continues past `int3`.
}

extern "x86-interrupt" fn double_fault_handler(frame: InterruptStackFrame, _error_code: u64) {
    serial_println!("[exception] DOUBLE FAULT at {:#x}", frame.instruction_pointer);
    println!("[exception] DOUBLE FAULT");
    halt_loop();
}

extern "x86-interrupt" fn page_fault_handler(frame: InterruptStackFrame, error_code: u64) {
    let address = cr2();
    serial_println!(
        "[exception] Page fault at {:#x} (rip {:#x}, error {:#x})",
        address,
        frame.instruction_pointer,
        error_code
    );
    println!("[exception] Page fault at {:#x}", address);
    println!("             error code: {:#x}", error_code);
    kill_if_user(&frame);
    halt_loop();
}

extern "x86-interrupt" fn keyboard_handler(_frame: InterruptStackFrame) {
    unsafe {
        let scancode = port::inb(0x60);
        crate::keyboard::handle_scancode(scancode);
    }
    send_eoi();
}

extern "x86-interrupt" fn mouse_handler(_frame: InterruptStackFrame) {
    unsafe {
        let byte = port::inb(0x60);
        crate::mouse::handle_byte(byte);
    }
    // IRQ12 lives on the slave PIC, so acknowledge it before the master.
    unsafe {
        port::outb(PIC2_COMMAND, 0x20);
    }
    send_eoi();
}

extern "x86-interrupt" fn default_handler(frame: InterruptStackFrame) {
    serial_println!("[exception] Unhandled exception at {:#x}", frame.instruction_pointer);
    println!("[exception] Unhandled exception at {:#x}", frame.instruction_pointer);
    kill_if_user(&frame);
    halt_loop();
}

extern "x86-interrupt" fn default_handler_with_err(frame: InterruptStackFrame, error_code: u64) {
    serial_println!(
        "[exception] Unhandled exception at {:#x} (error {:#x})",
        frame.instruction_pointer,
        error_code
    );
    println!(
        "[exception] Unhandled exception at {:#x}",
        frame.instruction_pointer
    );
    kill_if_user(&frame);
    halt_loop();
}
