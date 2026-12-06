//! CMOS Real-Time Clock (RTC) driver.
//!
//! Reads the wall-clock date and time from the PC's CMOS RTC (index port 0x70,
//! data port 0x71) so the desktop menu bar can show a real date and time. The
//! values are usually BCD-encoded; we honour the RTC's binary/24-hour mode flags
//! from status register B so both formats decode correctly.

use crate::port;

/// A snapshot of the RTC's date and time.
#[derive(Clone, Copy)]
pub struct DateTime {
    #[allow(dead_code)] // not yet displayed in the menu bar
    pub year: u16,
    pub month: u8,
    pub day: u8,
    /// 1 = Sunday .. 7 = Saturday.
    pub weekday: u8,
    /// 0..23 (24-hour).
    pub hour: u8,
    pub minute: u8,
    #[allow(dead_code)] // not yet displayed in the menu bar
    pub second: u8,
}

/// Read one CMOS register (`reg` is the index written to port 0x70).
fn read_reg(reg: u8) -> u8 {
    // SAFETY: port I/O is a privileged ring-0 instruction; we're in the kernel.
    unsafe {
        port::outb(0x70, reg);
        port::inb(0x71)
    }
}

/// Decode a CMOS value, which is BCD by default but can be raw binary when the
/// RTC's status register B has the binary flag set.
fn decode(v: u8, binary: bool) -> u8 {
    if binary {
        v
    } else {
        (v & 0x0F) + ((v >> 4) * 10)
    }
}

/// Read the current date and time.
pub fn read() -> DateTime {
    // Wait for an in-progress update to finish (status A bit 7), bounded so a
    // wedged RTC can't hang the kernel.
    let mut spins = 0;
    while read_reg(0x0A) & 0x80 != 0 && spins < 100_000 {
        spins += 1;
    }

    // Status register B: bit 2 = binary mode, bit 1 = 24-hour mode.
    let reg_b = read_reg(0x0B);
    let binary = reg_b & 0x04 != 0;
    let hour24 = reg_b & 0x02 != 0;

    let second = decode(read_reg(0x00), binary);
    let minute = decode(read_reg(0x02), binary);
    let weekday = decode(read_reg(0x06), binary);
    let day = decode(read_reg(0x07), binary);
    let month = decode(read_reg(0x08), binary);
    let year = decode(read_reg(0x09), binary) as u16 + 2000;

    // The hour register may be 24-hour or 12-hour (with a PM bit at 0x80).
    let hour_raw = read_reg(0x04);
    let hour = if hour24 {
        decode(hour_raw, binary) % 24
    } else {
        let pm = hour_raw & 0x80 != 0;
        let mut h = decode(hour_raw & 0x7F, binary) % 12;
        if pm {
            h += 12;
        }
        h
    };

    DateTime {
        year,
        month,
        day,
        weekday,
        hour,
        minute,
        second,
    }
}
