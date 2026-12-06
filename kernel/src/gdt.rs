//! Global Descriptor Table (GDT) and Task State Segment (TSS).
//!
//! Installs a 64-bit GDT with kernel and user segments, and a TSS whose RSP0
//! points at a dedicated kernel stack. RSP0 is the stack the CPU switches to
//! when an interrupt fires while running user (ring 3) code, so user mode can
//! never make the kernel execute on a ring-3 stack. IST1 points at a separate
//! double-fault stack. Limine hands us a working GDT; we replace it with our
//! own so we control the exact segment layout.
//!
//! # Segment layout
//!
//! ```text
//! index  selector  use
//! 0      0x00      null
//! 1      0x08      kernel code
//! 2      0x10      kernel data
//! 3      0x18      TSS (spans indices 3 and 4)
//! 5      0x28      user data   (DPL 3)  -> 0x2B with RPL 3
//! 6      0x30      user code   (DPL 3)  -> 0x33 with RPL 3
//! ```
//!
//! `sysret` forces user CS = STAR[63:48] + 16 and SS = STAR[63:48] + 8, so the
//! user data segment must sit immediately *before* the user code segment (see
//! `syscall.rs`, which uses STAR[63:48] = 0x20).

use core::mem::size_of;

// Segment selectors: index << 3 | RPL(0).
pub const CODE_SELECTOR: u16 = 0x08; // GDT index 1
pub const DATA_SELECTOR: u16 = 0x10; // GDT index 2
const TSS_SELECTOR: u16 = 0x18; // GDT index 3 (TSS descriptor spans 3 and 4)
pub const USER_DATA_SELECTOR: u16 = 0x28; // GDT index 5
pub const USER_CODE_SELECTOR: u16 = 0x30; // GDT index 6

/// User selectors with RPL 3, as loaded into CS/SS in ring 3.
pub const USER_DATA_RPL3: u16 = USER_DATA_SELECTOR | 3;
pub const USER_CODE_RPL3: u16 = USER_CODE_SELECTOR | 3;

/// Index of the IST (interrupt stack table) entry used for double faults.
pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;

/// The x86-64 Task State Segment (104 bytes). RSP0 and IST1 are used.
#[repr(C, packed)]
struct Tss {
    reserved0: u32,
    rsp0: u64,
    rsp1: u64,
    rsp2: u64,
    reserved1: u64,
    ist1: u64,
    ist2: u64,
    ist3: u64,
    ist4: u64,
    ist5: u64,
    ist6: u64,
    ist7: u64,
    reserved2: u64,
    reserved3: u16,
    iomap_base: u16,
}

impl Tss {
    const fn new() -> Self {
        Tss {
            reserved0: 0,
            rsp0: 0,
            rsp1: 0,
            rsp2: 0,
            reserved1: 0,
            ist1: 0,
            ist2: 0,
            ist3: 0,
            ist4: 0,
            ist5: 0,
            ist6: 0,
            ist7: 0,
            reserved2: 0,
            reserved3: 0,
            iomap_base: 0,
        }
    }
}

/// Dedicated stack for the double-fault handler (16-byte aligned).
/// The field is only used as raw storage pointed to by the IST entry.
#[repr(align(16))]
#[allow(dead_code)]
struct AlignedStack([u8; 8192]);

static mut DOUBLE_FAULT_STACK: AlignedStack = AlignedStack([0; 8192]);

/// Kernel stack used when an interrupt fires in user mode (loaded from RSP0).
/// Interrupts in ring 3 must never run on the user's stack, so the CPU switches
/// to this one via the TSS.
#[repr(align(16))]
#[allow(dead_code)]
struct PrivilegeStack([u8; 16384]);

static mut PRIVILEGE_STACK: PrivilegeStack = PrivilegeStack([0; 16384]);

static mut TSS: Tss = Tss::new();

/// The GDT: null, kernel code, kernel data, TSS, then user data and code.
#[repr(C, align(8))]
struct Gdt {
    null: u64,
    code: u64,
    data: u64,
    tss_low: u64,
    tss_high: u64,
    user_data: u64,
    user_code: u64,
}

impl Gdt {
    const fn new() -> Self {
        Gdt {
            null: 0,
            // 64-bit kernel code: access 0x9A, flags 0xA0 (granularity + long mode).
            code: segment_descriptor(0x9A, 0xA0),
            // Data: access 0x92, flags 0xCF (granularity + 32-bit).
            data: segment_descriptor(0x92, 0xCF),
            tss_low: 0,
            tss_high: 0,
            // User data: access 0xF2 (DPL 3), flags 0xCF.
            user_data: segment_descriptor(0xF2, 0xCF),
            // User code: access 0xFA (DPL 3), flags 0xA0 (long mode).
            user_code: segment_descriptor(0xFA, 0xA0),
        }
    }
}

static mut GDT: Gdt = Gdt::new();

/// Encode a code/data segment descriptor. Base and limit are ignored in long
/// mode, so only the access byte and flags are non-zero. `flags` is the whole
/// byte at bits 48..55 (low nibble = limit-high, high nibble = flags).
const fn segment_descriptor(access: u8, flags: u8) -> u64 {
    ((access as u64) << 40) | ((flags as u64) << 48)
}

/// Encode the 16-byte 64-bit TSS descriptor into its two 8-byte halves.
fn tss_descriptor(base: u64) -> (u64, u64) {
    let limit = (size_of::<Tss>() - 1) as u64; // 0x67
    let low = (limit & 0xFFFF)
        | ((base & 0xFF) << 16)
        | (((base >> 8) & 0xFF) << 24)
        | (((base >> 16) & 0xFF) << 32)
        | (0x89u64 << 40) // present, ring 0, 64-bit available TSS
        | (((base >> 24) & 0xFF) << 56);
    let high = (base >> 32) & 0xFFFF_FFFF;
    (low, high)
}

/// The 10-byte operand of `lgdt`.
#[repr(C, packed)]
struct GdtDescriptor {
    limit: u16,
    base: u64,
}

/// Load the GDT, TSS, and reload the segment registers.
pub fn init() {
    unsafe {
        // Point IST1 at the top of the dedicated double-fault stack.
        let stack_top = core::ptr::addr_of!(DOUBLE_FAULT_STACK) as u64
            + core::mem::size_of::<AlignedStack>() as u64;

        // RSP0: the kernel stack used for interrupts from user mode.
        let privilege_top = core::ptr::addr_of!(PRIVILEGE_STACK) as u64
            + core::mem::size_of::<PrivilegeStack>() as u64;

        let tss = &mut *core::ptr::addr_of_mut!(TSS);
        tss.ist1 = stack_top;
        tss.rsp0 = privilege_top;

        // The TSS descriptor needs the TSS's runtime (higher-half) address.
        let gdt = &mut *core::ptr::addr_of_mut!(GDT);
        let tss_base = core::ptr::addr_of!(TSS) as u64;
        let (lo, hi) = tss_descriptor(tss_base);
        gdt.tss_low = lo;
        gdt.tss_high = hi;

        let desc = GdtDescriptor {
            limit: (size_of::<Gdt>() - 1) as u16,
            base: core::ptr::addr_of!(GDT) as u64,
        };
        core::arch::asm!("lgdt [{}]", in(reg) &desc, options(nostack));

        reload_code_segment();
        reload_data_segments();
        load_tss();
    }
}

/// Point TSS.RSP0 at `rsp0` — the kernel stack the CPU will switch to on the
/// next trap from ring 3. Called by the scheduler on every process switch, so
/// each process's ring3->ring0 transitions land on its own private stack.
pub fn set_rsp0(rsp0: u64) {
    unsafe {
        let tss = &mut *core::ptr::addr_of_mut!(TSS);
        tss.rsp0 = rsp0;
    }
}

/// Load the Task Register with our TSS selector.
unsafe fn load_tss() {
    core::arch::asm!("ltr ax", in("ax") TSS_SELECTOR, options(nostack));
}

/// Reload CS via a far return so it indexes our new GDT.
unsafe fn reload_code_segment() {
    core::arch::asm!(
        "push {selector}",
        "lea {tmp}, [rip + 2f]",
        "push {tmp}",
        "retfq",
        "2:",
        selector = in(reg) CODE_SELECTOR as u64,
        tmp = out(reg) _,
    );
}

/// Reload the data/stack segment registers.
unsafe fn reload_data_segments() {
    core::arch::asm!(
        "mov ds, ax",
        "mov es, ax",
        "mov ss, ax",
        in("ax") DATA_SELECTOR,
        options(nostack, nomem),
    );
}
