//! Local APIC control.
//!
//! Limine hands off with the local APIC *enabled* but its LVT0 (ExtINT) line
//! masked. That effectively masks off the legacy 8259 PIC's INTR line, so PIC
//! interrupts (like our PIT timer) never reach the CPU. Since Phase 2 drives
//! interrupts through the remapped 8259 PIC, we disable the local APIC so the
//! CPU falls back to the legacy PIC interrupt path.

/// Read a model-specific register.
fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack),
        );
    }
    ((hi as u64) << 32) | (lo as u64)
}

/// Write a model-specific register.
fn wrmsr(msr: u32, value: u64) {
    let lo = value as u32;
    let hi = (value >> 32) as u32;
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") lo,
            in("edx") hi,
            options(nomem, nostack),
        );
    }
}

/// Disable the local APIC so the 8259 PIC drives interrupts directly.
pub fn disable() {
    const IA32_APIC_BASE: u32 = 0x1B;
    const APIC_ENABLE: u64 = 1 << 11;
    let base = rdmsr(IA32_APIC_BASE);
    wrmsr(IA32_APIC_BASE, base & !APIC_ENABLE);
}
