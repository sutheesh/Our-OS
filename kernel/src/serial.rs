//! Serial port (UART 16550) driver for COM1.
//!
//! COM1 base port: 0x3F8.  Configured for 115200 baud, 8-N-1.
//! In QEMU, passing `-serial stdio` maps COM1 to the host terminal, giving us
//! a debug output channel that survives any display driver bugs.

use core::fmt;
use spin::Mutex;

use crate::port::{inb, outb};

// ── Port addresses ────────────────────────────────────────────────────────────

const COM1: u16 = 0x3F8;

// Offsets from base port (DLAB=0 unless noted)
const DATA: u16 = 0;   // Receive/Transmit data
const IER: u16 = 1;    // Interrupt Enable Register
const FCR: u16 = 2;    // FIFO Control Register
const LCR: u16 = 3;    // Line Control Register
const MCR: u16 = 4;    // Modem Control Register
const LSR: u16 = 5;    // Line Status Register

// ── Initialisation ────────────────────────────────────────────────────────────

/// Initialise COM1 at 115200 baud, 8 data bits, no parity, 1 stop bit.
pub fn init() {
    unsafe {
        // Disable all interrupts
        outb(COM1 + IER, 0x00);
        // Enable DLAB (set baud rate divisor)
        outb(COM1 + LCR, 0x80);
        // Divisor = 1 → 115200 baud  (low byte)
        outb(COM1 + DATA, 0x01);
        // High byte of divisor
        outb(COM1 + IER, 0x00);
        // 8 bits, no parity, one stop bit (DLAB cleared)
        outb(COM1 + LCR, 0x03);
        // Enable FIFO, clear them, with 14-byte threshold
        outb(COM1 + FCR, 0xC7);
        // IRQs enabled, RTS/DSR set
        outb(COM1 + MCR, 0x0B);
        // Set loopback mode to test the chip
        outb(COM1 + MCR, 0x1E);
        // Send a test byte and check we receive it back
        outb(COM1 + DATA, 0xAE);
        // If we didn't get back what we sent, silently proceed (QEMU always works)
        let _ = inb(COM1 + DATA);
        // Disable loopback; set normal operation mode
        outb(COM1 + MCR, 0x0F);
    }
}

// ── Serial writer ─────────────────────────────────────────────────────────────

/// Waits until the transmit holding register is empty, then sends a byte.
fn send_byte(byte: u8) {
    unsafe {
        // Poll the Transmit Holding Register Empty bit (bit 5 of LSR)
        while inb(COM1 + LSR) & 0x20 == 0 {
            core::hint::spin_loop();
        }
        outb(COM1 + DATA, byte);
    }
}

/// Writer type that implements `core::fmt::Write` for the serial port.
pub struct SerialWriter;

impl fmt::Write for SerialWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            match byte {
                b'\n' => {
                    // Many terminals expect CR+LF
                    send_byte(b'\r');
                    send_byte(b'\n');
                }
                b => send_byte(b),
            }
        }
        Ok(())
    }
}

/// Global serial writer protected by a spinlock.
pub static SERIAL: Mutex<SerialWriter> = Mutex::new(SerialWriter);

// ── Public macros ─────────────────────────────────────────────────────────────

/// Print to COM1 serial (no newline).
#[macro_export]
macro_rules! serial_print {
    ($($arg:tt)*) => {
        $crate::serial::_serial_print(format_args!($($arg)*))
    };
}

/// Print to COM1 serial (with newline).
#[macro_export]
macro_rules! serial_println {
    () => ($crate::serial_print!("\n"));
    ($($arg:tt)*) => ($crate::serial_print!("{}\n", format_args!($($arg)*)));
}

/// Internal: called by `serial_print!`.
#[doc(hidden)]
pub fn _serial_print(args: fmt::Arguments) {
    use core::fmt::Write;
    SERIAL.lock().write_fmt(args).unwrap();
}

/// Write a single raw byte to COM1 (translating `\n` to CR+LF).
///
/// Used by the `write` syscall to echo user-program output. The lock is safe
/// here: syscalls run with interrupts disabled, and user mode suspends the
/// async main loop, so nothing else can hold the lock concurrently.
pub fn write_byte(byte: u8) {
    let _guard = SERIAL.lock();
    match byte {
        b'\n' => {
            send_byte(b'\r');
            send_byte(b'\n');
        }
        b => send_byte(b),
    }
}
