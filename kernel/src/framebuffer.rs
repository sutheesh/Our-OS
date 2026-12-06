//! Framebuffer text renderer.
//!
//! Limine hands us one or more *linear framebuffers* (see the framebuffer
//! request). Their `address` field is already a valid virtual address — Limine
//! maps framebuffer regions through its Higher Half Direct Map (HHDM).
//!
//! We render an embedded 8x8 bitmap font directly into the framebuffer so that
//! `print!` / `println!` put characters on the QEMU display.
//!
//! Why not the legacy VGA text buffer at 0xB8000? Limine's base revisions >= 1
//! drop the identity mapping of low memory, so 0xB8000 is no longer mapped and
//! writing to it page-faults. The framebuffer request is the supported way to
//! draw to the screen.

use core::fmt;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use alloc::vec;
use alloc::vec::Vec;
use spin::Mutex;

use limine::framebuffer::Framebuffer;

use crate::font_atlas::{FONT_DATA, FONT_GLYPHS, FONT_LINE_HEIGHT, Glyph};

// ── Font geometry ─────────────────────────────────────────────────────────────

pub const FONT_WIDTH: usize = 8;
pub const FONT_HEIGHT: usize = 8;

/// Public-domain 8x8 bitmap font (font8x8_basic, dhepper/font8x8).
/// Covers U+0000..=U+007F. Bit 0 of each row is the leftmost pixel.
pub const FONT: [[u8; 8]; 128] = [
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x00
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x01
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x02
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x03
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x04
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x05
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x06
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x07
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x08
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x09
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x0A
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x0B
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x0C
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x0D
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x0E
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x0F
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x10
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x11
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x12
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x13
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x14
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x15
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x16
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x17
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x18
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x19
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x1A
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x1B
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x1C
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x1D
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x1E
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x1F
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x20 ' '
    [0x18, 0x3C, 0x3C, 0x18, 0x18, 0x00, 0x18, 0x00], // 0x21 '!'
    [0x36, 0x36, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x22 '"'
    [0x36, 0x36, 0x7F, 0x36, 0x7F, 0x36, 0x36, 0x00], // 0x23 '#'
    [0x0C, 0x3E, 0x03, 0x1E, 0x30, 0x1F, 0x0C, 0x00], // 0x24 '$'
    [0x00, 0x63, 0x33, 0x18, 0x0C, 0x66, 0x63, 0x00], // 0x25 '%'
    [0x1C, 0x36, 0x1C, 0x6E, 0x3B, 0x33, 0x6E, 0x00], // 0x26 '&'
    [0x06, 0x06, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x27 '\''
    [0x18, 0x0C, 0x06, 0x06, 0x06, 0x0C, 0x18, 0x00], // 0x28 '('
    [0x06, 0x0C, 0x18, 0x18, 0x18, 0x0C, 0x06, 0x00], // 0x29 ')'
    [0x00, 0x66, 0x3C, 0xFF, 0x3C, 0x66, 0x00, 0x00], // 0x2A '*'
    [0x00, 0x0C, 0x0C, 0x3F, 0x0C, 0x0C, 0x00, 0x00], // 0x2B '+'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C, 0x06], // 0x2C ','
    [0x00, 0x00, 0x00, 0x3F, 0x00, 0x00, 0x00, 0x00], // 0x2D '-'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C, 0x00], // 0x2E '.'
    [0x60, 0x30, 0x18, 0x0C, 0x06, 0x03, 0x01, 0x00], // 0x2F '/'
    [0x3E, 0x63, 0x73, 0x7B, 0x6F, 0x67, 0x3E, 0x00], // 0x30 '0'
    [0x0C, 0x0E, 0x0C, 0x0C, 0x0C, 0x0C, 0x3F, 0x00], // 0x31 '1'
    [0x1E, 0x33, 0x30, 0x1C, 0x06, 0x33, 0x3F, 0x00], // 0x32 '2'
    [0x1E, 0x33, 0x30, 0x1C, 0x30, 0x33, 0x1E, 0x00], // 0x33 '3'
    [0x38, 0x3C, 0x36, 0x33, 0x7F, 0x30, 0x78, 0x00], // 0x34 '4'
    [0x3F, 0x03, 0x1F, 0x30, 0x30, 0x33, 0x1E, 0x00], // 0x35 '5'
    [0x1C, 0x06, 0x03, 0x1F, 0x33, 0x33, 0x1E, 0x00], // 0x36 '6'
    [0x3F, 0x33, 0x30, 0x18, 0x0C, 0x0C, 0x0C, 0x00], // 0x37 '7'
    [0x1E, 0x33, 0x33, 0x1E, 0x33, 0x33, 0x1E, 0x00], // 0x38 '8'
    [0x1E, 0x33, 0x33, 0x3E, 0x30, 0x18, 0x0E, 0x00], // 0x39 '9'
    [0x00, 0x0C, 0x0C, 0x00, 0x00, 0x0C, 0x0C, 0x00], // 0x3A ':'
    [0x00, 0x0C, 0x0C, 0x00, 0x00, 0x0C, 0x0C, 0x06], // 0x3B ';'
    [0x18, 0x0C, 0x06, 0x03, 0x06, 0x0C, 0x18, 0x00], // 0x3C '<'
    [0x00, 0x00, 0x3F, 0x00, 0x00, 0x3F, 0x00, 0x00], // 0x3D '='
    [0x06, 0x0C, 0x18, 0x30, 0x18, 0x0C, 0x06, 0x00], // 0x3E '>'
    [0x1E, 0x33, 0x30, 0x18, 0x0C, 0x00, 0x0C, 0x00], // 0x3F '?'
    [0x3E, 0x63, 0x7B, 0x7B, 0x7B, 0x03, 0x1E, 0x00], // 0x40 '@'
    [0x0C, 0x1E, 0x33, 0x33, 0x3F, 0x33, 0x33, 0x00], // 0x41 'A'
    [0x3F, 0x66, 0x66, 0x3E, 0x66, 0x66, 0x3F, 0x00], // 0x42 'B'
    [0x3C, 0x66, 0x03, 0x03, 0x03, 0x66, 0x3C, 0x00], // 0x43 'C'
    [0x1F, 0x36, 0x66, 0x66, 0x66, 0x36, 0x1F, 0x00], // 0x44 'D'
    [0x7F, 0x46, 0x16, 0x1E, 0x16, 0x46, 0x7F, 0x00], // 0x45 'E'
    [0x7F, 0x46, 0x16, 0x1E, 0x16, 0x06, 0x0F, 0x00], // 0x46 'F'
    [0x3C, 0x66, 0x03, 0x03, 0x73, 0x66, 0x7C, 0x00], // 0x47 'G'
    [0x33, 0x33, 0x33, 0x3F, 0x33, 0x33, 0x33, 0x00], // 0x48 'H'
    [0x1E, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x1E, 0x00], // 0x49 'I'
    [0x78, 0x30, 0x30, 0x30, 0x33, 0x33, 0x1E, 0x00], // 0x4A 'J'
    [0x67, 0x66, 0x36, 0x1E, 0x36, 0x66, 0x67, 0x00], // 0x4B 'K'
    [0x0F, 0x06, 0x06, 0x06, 0x46, 0x66, 0x7F, 0x00], // 0x4C 'L'
    [0x63, 0x77, 0x7F, 0x7F, 0x6B, 0x63, 0x63, 0x00], // 0x4D 'M'
    [0x63, 0x67, 0x6F, 0x7B, 0x73, 0x63, 0x63, 0x00], // 0x4E 'N'
    [0x1C, 0x36, 0x63, 0x63, 0x63, 0x36, 0x1C, 0x00], // 0x4F 'O'
    [0x3F, 0x66, 0x66, 0x3E, 0x06, 0x06, 0x0F, 0x00], // 0x50 'P'
    [0x1E, 0x33, 0x33, 0x33, 0x3B, 0x1E, 0x38, 0x00], // 0x51 'Q'
    [0x3F, 0x66, 0x66, 0x3E, 0x36, 0x66, 0x67, 0x00], // 0x52 'R'
    [0x1E, 0x33, 0x07, 0x0E, 0x38, 0x33, 0x1E, 0x00], // 0x53 'S'
    [0x3F, 0x2D, 0x0C, 0x0C, 0x0C, 0x0C, 0x1E, 0x00], // 0x54 'T'
    [0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x3F, 0x00], // 0x55 'U'
    [0x33, 0x33, 0x33, 0x33, 0x33, 0x1E, 0x0C, 0x00], // 0x56 'V'
    [0x63, 0x63, 0x63, 0x6B, 0x7F, 0x77, 0x63, 0x00], // 0x57 'W'
    [0x63, 0x63, 0x36, 0x1C, 0x1C, 0x36, 0x63, 0x00], // 0x58 'X'
    [0x33, 0x33, 0x33, 0x1E, 0x0C, 0x0C, 0x1E, 0x00], // 0x59 'Y'
    [0x7F, 0x63, 0x31, 0x18, 0x4C, 0x66, 0x7F, 0x00], // 0x5A 'Z'
    [0x1E, 0x06, 0x06, 0x06, 0x06, 0x06, 0x1E, 0x00], // 0x5B '['
    [0x03, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x40, 0x00], // 0x5C '\'
    [0x1E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x1E, 0x00], // 0x5D ']'
    [0x08, 0x1C, 0x36, 0x63, 0x00, 0x00, 0x00, 0x00], // 0x5E '^'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF], // 0x5F '_'
    [0x0C, 0x0C, 0x18, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x60 '`'
    [0x00, 0x00, 0x1E, 0x30, 0x3E, 0x33, 0x6E, 0x00], // 0x61 'a'
    [0x07, 0x06, 0x06, 0x3E, 0x66, 0x66, 0x3B, 0x00], // 0x62 'b'
    [0x00, 0x00, 0x1E, 0x33, 0x03, 0x33, 0x1E, 0x00], // 0x63 'c'
    [0x38, 0x30, 0x30, 0x3E, 0x33, 0x33, 0x6E, 0x00], // 0x64 'd'
    [0x00, 0x00, 0x1E, 0x33, 0x3F, 0x03, 0x1E, 0x00], // 0x65 'e'
    [0x1C, 0x36, 0x06, 0x0F, 0x06, 0x06, 0x0F, 0x00], // 0x66 'f'
    [0x00, 0x00, 0x6E, 0x33, 0x33, 0x3E, 0x30, 0x1F], // 0x67 'g'
    [0x07, 0x06, 0x36, 0x6E, 0x66, 0x66, 0x67, 0x00], // 0x68 'h'
    [0x0C, 0x00, 0x0E, 0x0C, 0x0C, 0x0C, 0x1E, 0x00], // 0x69 'i'
    [0x30, 0x00, 0x30, 0x30, 0x30, 0x33, 0x33, 0x1E], // 0x6A 'j'
    [0x07, 0x06, 0x66, 0x36, 0x1E, 0x36, 0x67, 0x00], // 0x6B 'k'
    [0x0E, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x1E, 0x00], // 0x6C 'l'
    [0x00, 0x00, 0x33, 0x7F, 0x7F, 0x6B, 0x63, 0x00], // 0x6D 'm'
    [0x00, 0x00, 0x1F, 0x33, 0x33, 0x33, 0x33, 0x00], // 0x6E 'n'
    [0x00, 0x00, 0x1E, 0x33, 0x33, 0x33, 0x1E, 0x00], // 0x6F 'o'
    [0x00, 0x00, 0x3B, 0x66, 0x66, 0x3E, 0x06, 0x0F], // 0x70 'p'
    [0x00, 0x00, 0x6E, 0x33, 0x33, 0x3E, 0x30, 0x78], // 0x71 'q'
    [0x00, 0x00, 0x3B, 0x6E, 0x66, 0x06, 0x0F, 0x00], // 0x72 'r'
    [0x00, 0x00, 0x3E, 0x03, 0x1E, 0x30, 0x1F, 0x00], // 0x73 's'
    [0x08, 0x0C, 0x3E, 0x0C, 0x0C, 0x2C, 0x18, 0x00], // 0x74 't'
    [0x00, 0x00, 0x33, 0x33, 0x33, 0x33, 0x6E, 0x00], // 0x75 'u'
    [0x00, 0x00, 0x33, 0x33, 0x33, 0x1E, 0x0C, 0x00], // 0x76 'v'
    [0x00, 0x00, 0x63, 0x6B, 0x7F, 0x7F, 0x36, 0x00], // 0x77 'w'
    [0x00, 0x00, 0x63, 0x36, 0x1C, 0x36, 0x63, 0x00], // 0x78 'x'
    [0x00, 0x00, 0x33, 0x33, 0x33, 0x3E, 0x30, 0x1F], // 0x79 'y'
    [0x00, 0x00, 0x3F, 0x19, 0x0C, 0x26, 0x3F, 0x00], // 0x7A 'z'
    [0x38, 0x0C, 0x0C, 0x07, 0x0C, 0x0C, 0x38, 0x00], // 0x7B '{'
    [0x18, 0x18, 0x18, 0x00, 0x18, 0x18, 0x18, 0x00], // 0x7C '|'
    [0x07, 0x0C, 0x0C, 0x38, 0x0C, 0x0C, 0x07, 0x00], // 0x7D '}'
    [0x6E, 0x3B, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x7E '~'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x7F
];

// ── Framebuffer description ───────────────────────────────────────────────────

/// A minimal description of the framebuffer we render into.
#[derive(Clone, Copy)]
struct FbInfo {
    addr: *mut u8,
    width: usize,
    height: usize,
    /// Bytes per scanline (may be larger than width * bpp/8).
    pitch: usize,
    bpp: usize,
    red_shift: u8,
    green_shift: u8,
    blue_shift: u8,
}

impl FbInfo {
    /// Write a single 8-bit-per-channel RGB pixel. Supports 24bpp and 32bpp
    /// (the formats QEMU/Limine use); silently ignores anything else.
    #[inline]
    fn put_pixel(&self, x: usize, y: usize, r: u8, g: u8, b: u8) {
        if x >= self.width || y >= self.height {
            return;
        }
        let bytes_per_pixel = self.bpp / 8;
        if bytes_per_pixel != 3 && bytes_per_pixel != 4 {
            return;
        }
        let offset = y * self.pitch + x * bytes_per_pixel;
        // SAFETY: `addr` points to the HHDM-mapped framebuffer, sized
        // width*height*pitch bytes, and offset stays within it.
        unsafe {
            let p = self.addr.add(offset);
            for (value, shift) in [(r, self.red_shift), (g, self.green_shift), (b, self.blue_shift)] {
                let byte = (shift / 8) as usize;
                if byte < bytes_per_pixel {
                    core::ptr::write_volatile(p.add(byte), value);
                }
            }
        }
    }
}

// ── Writer ────────────────────────────────────────────────────────────────────

/// Draws text into the framebuffer, maintaining a cursor and scrolling.
pub struct Writer {
    x: usize,
    y: usize,
    fb: FbInfo,
    fg: [u8; 3],
    bg: [u8; 3],
}

// SAFETY: The framebuffer is a fixed MMIO region accessed only through the
// single global `WRITER` Mutex, which guarantees exclusive access.
unsafe impl Send for Writer {}

impl Writer {
    const fn new() -> Self {
        Writer {
            x: 0,
            y: 0,
            fb: FbInfo {
                addr: core::ptr::null_mut(),
                width: 0,
                height: 0,
                pitch: 0,
                bpp: 0,
                red_shift: 0,
                green_shift: 0,
                blue_shift: 0,
            },
            fg: [0xFF, 0xFF, 0xFF],
            bg: [0x00, 0x00, 0x00],
        }
    }

    /// Point the writer at a framebuffer and clear it.
    fn attach(&mut self, fb: &Framebuffer) {
        self.fb = FbInfo {
            addr: fb.address() as *mut u8,
            width: fb.width as usize,
            height: fb.height as usize,
            pitch: fb.pitch as usize,
            bpp: fb.bpp as usize,
            red_shift: fb.red_mask_shift,
            green_shift: fb.green_mask_shift,
            blue_shift: fb.blue_mask_shift,
        };
        self.x = 0;
        self.y = 0;
        self.clear();
    }

    /// Blank the whole framebuffer with the background colour.
    fn clear(&mut self) {
        if self.fb.addr.is_null() {
            return;
        }
        let len = self.fb.height * self.fb.pitch;
        // SAFETY: `addr` points to `len` bytes of framebuffer memory.
        unsafe {
            core::ptr::write_bytes(self.fb.addr, 0, len);
        }
    }

    /// Scroll the whole framebuffer up by one text row.
    fn scroll(&mut self) {
        if self.fb.addr.is_null() {
            return;
        }
        let total = self.fb.height * self.fb.pitch;
        let row_bytes = FONT_HEIGHT * self.fb.pitch;
        // SAFETY: `addr` points to `total` bytes of framebuffer memory.
        unsafe {
            let fb = core::slice::from_raw_parts_mut(self.fb.addr, total);
            fb.copy_within(row_bytes.., 0);
            for byte in &mut fb[total - row_bytes..] {
                *byte = 0;
            }
        }
    }

    /// Draw one glyph at the current cursor and advance it.
    fn draw_char(&mut self, c: u8) {
        let glyph = FONT[(c as usize) & 0x7F];
        for (row, &bits) in glyph.iter().enumerate() {
            for col in 0..FONT_WIDTH {
                let on = (bits & (1 << col)) != 0;
                let color = if on { self.fg } else { self.bg };
                self.fb
                    .put_pixel(self.x + col, self.y + row, color[0], color[1], color[2]);
            }
        }
        self.x += FONT_WIDTH;
        if self.x + FONT_WIDTH > self.fb.width {
            self.new_line();
        }
    }

    fn new_line(&mut self) {
        self.x = 0;
        self.y += FONT_HEIGHT;
        if self.y + FONT_HEIGHT > self.fb.height {
            self.scroll();
            self.y = self.fb.height - FONT_HEIGHT;
        }
    }

    fn write_byte(&mut self, byte: u8) {
        if self.fb.addr.is_null() {
            return;
        }
        match byte {
            b'\n' => self.new_line(),
            // Backspace: move left one cell and erase the glyph.
            0x08 => {
                if self.x >= FONT_WIDTH {
                    self.x -= FONT_WIDTH;
                } else if self.y >= FONT_HEIGHT {
                    // Wrap to the end of the previous line.
                    self.y -= FONT_HEIGHT;
                    self.x = (self.fb.width / FONT_WIDTH - 1) * FONT_WIDTH;
                }
                // Erase the glyph at the new cursor position.
                self.draw_char(b' ');
                self.x -= FONT_WIDTH;
            }
            // Printable ASCII drawn as-is; everything else becomes '?'.
            0x20..=0x7E => self.draw_char(byte),
            _ => self.draw_char(b'?'),
        }
    }

    fn write_string(&mut self, s: &str) {
        for byte in s.bytes() {
            self.write_byte(byte);
        }
    }
}

impl fmt::Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_string(s);
        Ok(())
    }
}

// ── Global writer ─────────────────────────────────────────────────────────────

/// The one global framebuffer writer, protected by a spinlock.
pub static WRITER: Mutex<Writer> = Mutex::new(Writer::new());

/// Point the global writer at `fb` (from the Limine framebuffer request) and
/// remember the screen dimensions.
///
/// This runs before the heap exists, so the GUI back buffer is allocated
/// separately by [`init_backbuffer`] once the allocator is up.
pub fn init(fb: &Framebuffer) {
    WRITER.lock().attach(fb);
    *DIMS.lock() = (fb.width as usize, fb.height as usize);
}

/// Allocate the GUI back buffer to match the screen. Call once, after the heap
/// allocator has been initialised.
pub fn init_backbuffer() {
    let (width, height) = *DIMS.lock();
    *BACKBUFFER.lock() = Some(BackBuffer {
        width,
        height,
        pixels: vec![0u32; width * height],
    });
}

// ── Public macros ─────────────────────────────────────────────────────────────

/// Print to the framebuffer (no newline).
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::framebuffer::_print(format_args!($($arg)*))
    };
}

/// Print to the framebuffer (with newline).
#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}

/// Internal: called by the `print!` macro.
#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    WRITER.lock().write_fmt(args).unwrap();
}

/// Write a single raw byte to the framebuffer.
///
/// Used by the `write` syscall to echo user-program output. The lock is safe
/// here for the same reason as [`crate::serial::write_byte`]: syscalls run with
/// interrupts disabled and the async main loop is suspended during user mode.
pub fn write_byte(byte: u8) {
    WRITER.lock().write_byte(byte);
}

// ── Back buffer & GUI primitives ─────────────────────────────────────────────
//
// The console (`Writer` above) draws characters straight into the framebuffer
// MMIO. For the compositor we instead render into a software *back buffer* (one
// u32 0xRRGGBB pixel per screen pixel) and `blit` it to the real framebuffer in
// one go. Drawing every primitive into RAM first kills flicker and lets the
// compositor build a frame from many windows before any pixel hits the screen.

/// One u32 0xRRGGBB pixel per screen pixel.
struct BackBuffer {
    width: usize,
    height: usize,
    pixels: Vec<u32>,
}

/// Screen dimensions captured at init (before the heap is available).
static DIMS: Mutex<(usize, usize)> = Mutex::new((0, 0));

/// The GUI back buffer (allocated in [`init_backbuffer`]).
static BACKBUFFER: Mutex<Option<BackBuffer>> = Mutex::new(None);

/// Screen-space bounding box that's changed since the last [`flush`], in
/// half-open form (`x1`/`y1` exclusive). Empty is represented by the
/// `x0 = usize::MAX, x1 = 0` sentinel pair (so any real rectangle merged in
/// makes `x0 < x1`).
static DIRTY_X0: AtomicUsize = AtomicUsize::new(usize::MAX);
static DIRTY_Y0: AtomicUsize = AtomicUsize::new(usize::MAX);
static DIRTY_X1: AtomicUsize = AtomicUsize::new(0);
static DIRTY_Y1: AtomicUsize = AtomicUsize::new(0);

/// PIT tick (see `interrupts::ticks`) at the last successful [`flush`].
static LAST_FLUSH_TICK: AtomicU64 = AtomicU64::new(0);

/// Minimum PIT ticks (100 Hz) between two *content* flushes (a full
/// `composite` + blit) — caps that path at ~50 FPS so a burst of interrupts
/// can't force the expensive full-desktop repaint on every single one of
/// them. Left conservative on purpose: `composite` always redraws the
/// wallpaper (and therefore the whole screen) regardless of what actually
/// changed, so this is the one path where the old "touch everything every
/// time" cost still applies.
const MIN_CONTENT_FLUSH_INTERVAL_TICKS: u64 = 2;

/// Minimum PIT ticks between two *cursor-only* flushes. Only 1 tick — i.e.
/// no extra throttling beyond the PIT's own 100 Hz resolution — because
/// `redraw_cursor_only` touches a couple of ~12x16 regions, not the whole
/// screen; the conservative cap that `composite` needs would just make
/// cursor movement feel less fluid for no benefit here.
const MIN_CURSOR_FLUSH_INTERVAL_TICKS: u64 = 1;

/// Pack 8-bit RGB channels into a 0xRRGGBB u32.
pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

/// The screen size in pixels (0x0 if the framebuffer isn't attached yet).
pub fn screen_size() -> (usize, usize) {
    *DIMS.lock()
}

/// Grow the pending dirty rectangle to cover `(x0, y0)..(x1, y1)`.
///
/// Every drawing primitive below calls this with its own (already-clipped)
/// bounds instead of just flipping a boolean, so [`flush`] only ever blits
/// the screen pixels something actually wrote to. For the common case of
/// just the cursor moving, that's a few hundred pixels instead of the
/// ~1,000,000 a full-screen blit would touch — see `compositor::redraw_cursor_only`.
fn mark_dirty_rect(x0: usize, y0: usize, x1: usize, y1: usize) {
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    DIRTY_X0.fetch_min(x0, Ordering::Relaxed);
    DIRTY_Y0.fetch_min(y0, Ordering::Relaxed);
    DIRTY_X1.fetch_max(x1, Ordering::Relaxed);
    DIRTY_Y1.fetch_max(y1, Ordering::Relaxed);
}

/// Blit the pending dirty rectangle, if any, to the real framebuffer.
pub fn flush() {
    let x0 = DIRTY_X0.swap(usize::MAX, Ordering::Relaxed);
    let y0 = DIRTY_Y0.swap(usize::MAX, Ordering::Relaxed);
    let x1 = DIRTY_X1.swap(0, Ordering::Relaxed);
    let y1 = DIRTY_Y1.swap(0, Ordering::Relaxed);
    if x0 < x1 && y0 < y1 {
        blit_rect(x0, y0, x1, y1);
        LAST_FLUSH_TICK.store(crate::interrupts::ticks(), Ordering::Relaxed);
    }
}

/// Whether enough time has passed since the last flush to attempt a full
/// `composite` + blit — bounds that path's worst-case rate regardless of how
/// many interrupts fire in a burst. Doesn't imply anything is actually
/// dirty; [`flush`] is a no-op on its own if nothing was marked.
pub fn content_redraw_allowed() -> bool {
    let now = crate::interrupts::ticks();
    let last = LAST_FLUSH_TICK.load(Ordering::Relaxed);
    now.saturating_sub(last) >= MIN_CONTENT_FLUSH_INTERVAL_TICKS
}

/// Whether enough time has passed to attempt another cursor-only redraw —
/// see [`MIN_CURSOR_FLUSH_INTERVAL_TICKS`] for why this is looser than
/// [`content_redraw_allowed`].
pub fn cursor_redraw_allowed() -> bool {
    let now = crate::interrupts::ticks();
    let last = LAST_FLUSH_TICK.load(Ordering::Relaxed);
    now.saturating_sub(last) >= MIN_CURSOR_FLUSH_INTERVAL_TICKS
}

/// Copy one rectangle of the back buffer to the real framebuffer (converting
/// 0xRRGGBB into the framebuffer's native format).
fn blit_rect(x0: usize, y0: usize, x1: usize, y1: usize) {
    let writer = WRITER.lock();
    let fb = writer.fb;
    drop(writer);
    let buf = BACKBUFFER.lock();
    let Some(buf) = &*buf else { return };
    if fb.addr.is_null() || fb.width == 0 || fb.height == 0 {
        return;
    }
    let x1 = x1.min(fb.width);
    let y1 = y1.min(fb.height);
    for y in y0..y1 {
        for x in x0..x1 {
            let c = buf.pixels[y * fb.width + x];
            let r = ((c >> 16) & 0xFF) as u8;
            let g = ((c >> 8) & 0xFF) as u8;
            let b = (c & 0xFF) as u8;
            fb.put_pixel(x, y, r, g, b);
        }
    }
}

/// Copy a `w x h` rectangle of the back buffer into `dst` (row-major
/// 0xRRGGBB), clipped to the screen. The inverse of [`blit_region`]: used to
/// save what's under the cursor before it's drawn, so a later cursor-only
/// move can restore it cheaply instead of repainting everything.
pub fn capture_region(x: usize, y: usize, w: usize, h: usize, dst: &mut [u32]) {
    let buf = BACKBUFFER.lock();
    let Some(b) = &*buf else { return };
    let x1 = x.saturating_add(w).min(b.width);
    let y1 = y.saturating_add(h).min(b.height);
    for yy in y..y1 {
        for xx in x..x1 {
            dst[(yy - y) * w + (xx - x)] = b.pixels[yy * b.width + xx];
        }
    }
}

/// Write one pixel into the back buffer (clipped to the screen).
pub fn put_pixel(x: usize, y: usize, color: u32) {
    let mut buf = BACKBUFFER.lock();
    if let Some(b) = buf.as_mut() {
        if x < b.width && y < b.height {
            b.pixels[y * b.width + x] = color;
            mark_dirty_rect(x, y, x + 1, y + 1);
        }
    }
}

/// Fill an axis-aligned rectangle in the back buffer (clipped to the screen).
pub fn fill_rect(x: usize, y: usize, w: usize, h: usize, color: u32) {
    let mut buf = BACKBUFFER.lock();
    if let Some(b) = buf.as_mut() {
        let x1 = x.saturating_add(w).min(b.width);
        let y1 = y.saturating_add(h).min(b.height);
        for yy in y..y1 {
            for xx in x..x1 {
                b.pixels[yy * b.width + xx] = color;
            }
        }
        mark_dirty_rect(x, y, x1, y1);
    }
}

/// Draw a one-pixel rectangle outline in the back buffer.
pub fn draw_rect(x: usize, y: usize, w: usize, h: usize, color: u32) {
    if w == 0 || h == 0 {
        return;
    }
    fill_rect(x, y, w, 1, color);
    fill_rect(x, y + h - 1, w, 1, color);
    fill_rect(x, y, 1, h, color);
    fill_rect(x + w - 1, y, 1, h, color);
}

/// Draw a line with Bresenham's algorithm (clipped per-pixel).
/// Part of the drawing API; not yet exercised by the compositor.
#[allow(dead_code)]
pub fn draw_line(x0: i32, y0: i32, x1: i32, y1: i32, color: u32) {
    let mut x = x0;
    let mut y = y0;
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        if x >= 0 && y >= 0 {
            put_pixel(x as usize, y as usize, color);
        }
        if x == x1 && y == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

/// Copy a `w x h` row-major 0xRRGGBB buffer into the back buffer at `(x, y)`,
/// clipped to the screen.
pub fn blit_region(x: usize, y: usize, w: usize, h: usize, src: &[u32]) {
    let mut buf = BACKBUFFER.lock();
    if let Some(b) = buf.as_mut() {
        let x1 = x.saturating_add(w).min(b.width);
        let y1 = y.saturating_add(h).min(b.height);
        for yy in y..y1 {
            for xx in x..x1 {
                b.pixels[yy * b.width + xx] = src[(yy - y) * w + (xx - x)];
            }
        }
        mark_dirty_rect(x, y, x1, y1);
    }
}

// ── Glassmorphic & Modern 2D Primitives ──────────────────────────────────────

/// Alpha-blend foreground color `fg` over background `bg` with `alpha` (0 = fully transparent, 255 = fully opaque).
#[inline]
pub fn blend_color(bg: u32, fg: u32, alpha: u8) -> u32 {
    if alpha == 255 {
        return fg;
    }
    if alpha == 0 {
        return bg;
    }
    let a = alpha as u32;
    let inv_a = 255 - a;

    let br = (bg >> 16) & 0xFF;
    let bg_g = (bg >> 8) & 0xFF;
    let bb = bg & 0xFF;

    let fr = (fg >> 16) & 0xFF;
    let fg_g = (fg >> 8) & 0xFF;
    let fb = fg & 0xFF;

    let r = ((fr * a + br * inv_a) >> 8) & 0xFF;
    let g = ((fg_g * a + bg_g * inv_a) >> 8) & 0xFF;
    let b = ((fb * a + bb * inv_a) >> 8) & 0xFF;

    rgb(r as u8, g as u8, b as u8)
}

/// Fill an axis-aligned rectangle with alpha blending.
pub fn fill_rect_alpha(x: usize, y: usize, w: usize, h: usize, color: u32, alpha: u8) {
    if alpha == 0 || w == 0 || h == 0 {
        return;
    }
    let mut buf = BACKBUFFER.lock();
    if let Some(b) = buf.as_mut() {
        let x1 = x.saturating_add(w).min(b.width);
        let y1 = y.saturating_add(h).min(b.height);
        for yy in y..y1 {
            let row_idx = yy * b.width;
            for xx in x..x1 {
                let idx = row_idx + xx;
                b.pixels[idx] = blend_color(b.pixels[idx], color, alpha);
            }
        }
        mark_dirty_rect(x, y, x1, y1);
    }
}

/// Draw a soft multi-pass drop shadow around a rectangle (for floating windows and dock).
pub fn draw_drop_shadow(x: usize, y: usize, w: usize, h: usize, radius: usize, shadow_size: usize) {
    if shadow_size == 0 {
        return;
    }
    let shadow_color = rgb(0x05, 0x05, 0x0C);
    // Draw expanding layers of alpha rectangles
    for i in 1..=shadow_size {
        let alpha = (35 / i) as u8;
        let sx = x.saturating_sub(i);
        let sy = y.saturating_sub(i);
        let sw = w + 2 * i;
        let sh = h + 2 * i;
        fill_rounded_rect_alpha(sx, sy, sw, sh, radius + i, shadow_color, alpha);
    }
}

/// Fill a rounded rectangle with frosted glass styling and a specular top highlight.
pub fn fill_rounded_rect_glass(
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    radius: usize,
    bg_color: u32,
    alpha: u8,
    border_color: u32,
    border_alpha: u8,
) {
    if w == 0 || h == 0 {
        return;
    }
    let r = radius.min(w / 2).min(h / 2);
    let mut buf = BACKBUFFER.lock();
    if let Some(b) = buf.as_mut() {
        let x1 = x.saturating_add(w).min(b.width);
        let y1 = y.saturating_add(h).min(b.height);

        for yy in y..y1 {
            let dy = yy - y;
            let row_idx = yy * b.width;

            for xx in x..x1 {
                let dx = xx - x;

                // Check corner rounding
                let in_top_left = dx < r && dy < r;
                let in_top_right = dx >= w - r && dy < r;
                let in_bottom_left = dx < r && dy >= h - r;
                let in_bottom_right = dx >= w - r && dy >= h - r;

                let mut inside = true;
                if in_top_left {
                    let cx = r - 1 - dx;
                    let cy = r - 1 - dy;
                    if cx * cx + cy * cy > r * r {
                        inside = false;
                    }
                } else if in_top_right {
                    let cx = dx - (w - r);
                    let cy = r - 1 - dy;
                    if cx * cx + cy * cy > r * r {
                        inside = false;
                    }
                } else if in_bottom_left {
                    let cx = r - 1 - dx;
                    let cy = dy - (h - r);
                    if cx * cx + cy * cy > r * r {
                        inside = false;
                    }
                } else if in_bottom_right {
                    let cx = dx - (w - r);
                    let cy = dy - (h - r);
                    if cx * cx + cy * cy > r * r {
                        inside = false;
                    }
                }

                if inside {
                    let idx = row_idx + xx;
                    let mut color = bg_color;
                    let mut a = alpha;

                    // 1px Specular top/left glass highlight
                    if dy == 0 || (dx == 0 && dy < h) {
                        color = rgb(0xFF, 0xFF, 0xFF);
                        a = a.saturating_add(60);
                    } else if border_alpha > 0 && (dy == h - 1 || dx == w - 1) {
                        color = border_color;
                        a = border_alpha;
                    }

                    b.pixels[idx] = blend_color(b.pixels[idx], color, a);
                }
            }
        }
        mark_dirty_rect(x, y, x1, y1);
    }
}

/// Fill a solid circle at `(cx, cy)` with radius `r`.
pub fn fill_circle(cx: i32, cy: i32, r: i32, color: u32) {
    if r <= 0 {
        return;
    }
    let mut buf = BACKBUFFER.lock();
    if let Some(b) = buf.as_mut() {
        let min_y = (cy - r).max(0) as usize;
        let max_y = (cy + r).min(b.height as i32 - 1) as usize;
        let min_x = (cx - r).max(0) as usize;
        let max_x = (cx + r).min(b.width as i32 - 1) as usize;

        for y in min_y..=max_y {
            let dy = y as i32 - cy;
            let row_idx = y * b.width;
            for x in min_x..=max_x {
                let dx = x as i32 - cx;
                let dist_sq = dx * dx + dy * dy;
                if dist_sq <= r * r {
                    b.pixels[row_idx + x] = color;
                }
            }
        }
        mark_dirty_rect(min_x, min_y, max_x + 1, max_y + 1);
    }
}

// ── Modern typography: anti-aliased proportional UI font ─────────────────────
//
// UI text is drawn from a pre-rendered anti-aliased glyph atlas (San Francisco,
// see `font_atlas.rs`). Glyphs are proportional and alpha-blended, giving
// native-quality text without a runtime font engine. UI code measures text with
// `text_width` and spaces lines by `text_height`.

/// Width in pixels of a string rendered with the UI font (sum of glyph advances).
pub fn text_width(s: &str) -> usize {
    s.bytes().map(char_advance).sum()
}

/// Line height in pixels for the UI font.
pub fn text_height() -> usize {
    FONT_LINE_HEIGHT
}

/// Horizontal advance of a single character in the UI font.
pub fn char_advance(c: u8) -> usize {
    glyph_for(c).advance as usize
}

/// Look up the atlas entry for `c` (non-printable bytes map to '?').
fn glyph_for(c: u8) -> &'static Glyph {
    if (0x20..=0x7E).contains(&c) {
        &FONT_GLYPHS[(c - 0x20) as usize]
    } else {
        &FONT_GLYPHS[(b'?' - 0x20) as usize]
    }
}

/// Draw one anti-aliased glyph into a pixel buffer, blending `fg` over the
/// pixels already there (transparent background).
pub fn draw_glyph(buf: &mut [u32], stride: usize, x: usize, y: usize, c: u8, fg: u32) {
    let g = glyph_for(c);
    let w = g.advance as usize;
    let h = FONT_LINE_HEIGHT;
    let data = &FONT_DATA[g.offset as usize..g.offset as usize + w * h];
    for row in 0..h {
        for col in 0..w {
            let a = data[row * w + col];
            if a == 0 {
                continue;
            }
            let px = x + col;
            if px >= stride {
                continue;
            }
            let idx = (y + row) * stride + px;
            if idx >= buf.len() {
                continue;
            }
            buf[idx] = blend_color(buf[idx], fg, a);
        }
    }
}

/// Draw a string into a pixel buffer, returning the x coordinate just past the
/// last glyph.
pub fn draw_text(buf: &mut [u32], stride: usize, x: usize, y: usize, s: &str, fg: u32) -> usize {
    let mut cx = x;
    for &c in s.as_bytes() {
        draw_glyph(buf, stride, cx, y, c, fg);
        cx += char_advance(c);
    }
    cx
}

/// Draw text into the back buffer (transparent background).
pub fn put_text(x: usize, y: usize, s: &str, fg: u32) {
    let mut buf = BACKBUFFER.lock();
    if let Some(b) = buf.as_mut() {
        draw_text(&mut b.pixels, b.width, x, y, s, fg);
        let x1 = (x + text_width(s)).min(b.width);
        let y1 = (y + text_height()).min(b.height);
        mark_dirty_rect(x, y, x1, y1);
    }
}

// ── Backdrop blur (acrylic) & clean rounded rectangles ───────────────────────

/// Reusable scratch row/column buffer for `blur_region`, sized on demand and
/// kept across frames to avoid per-frame allocation.
static BLUR_SCRATCH: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Box-blur the back-buffer region `(x, y, w, h)` with the given radius. Used to
/// build Windows 11-style acrylic surfaces: blur the backdrop first, then tint.
pub fn blur_region(x: usize, y: usize, w: usize, h: usize, radius: usize) {
    if radius == 0 || w == 0 || h == 0 {
        return;
    }
    let mut scratch = BLUR_SCRATCH.lock();
    if scratch.len() < w.max(h) {
        scratch.resize(w.max(h), 0);
    }

    let mut buf = BACKBUFFER.lock();
    let Some(b) = buf.as_mut() else { return };

    let x1 = x.saturating_add(w).min(b.width);
    let y1 = y.saturating_add(h).min(b.height);
    if x >= x1 || y >= y1 {
        return;
    }
    let w = x1 - x;
    let h = y1 - y;
    let width = b.width;

    // Horizontal pass.
    for yy in y..y1 {
        let row = yy * width;
        for i in 0..w {
            scratch[i] = b.pixels[row + x + i];
        }
        for i in 0..w {
            let lo = i.saturating_sub(radius);
            let hi = (i + radius).min(w - 1);
            let mut r = 0u32;
            let mut g = 0u32;
            let mut bl = 0u32;
            let mut cnt = 0u32;
            for k in lo..=hi {
                let c = scratch[k];
                r += (c >> 16) & 0xFF;
                g += (c >> 8) & 0xFF;
                bl += c & 0xFF;
                cnt += 1;
            }
            b.pixels[row + x + i] = ((r / cnt) << 16) | ((g / cnt) << 8) | (bl / cnt);
        }
    }

    // Vertical pass.
    for xx in x..x1 {
        for i in 0..h {
            scratch[i] = b.pixels[(y + i) * width + xx];
        }
        for i in 0..h {
            let lo = i.saturating_sub(radius);
            let hi = (i + radius).min(h - 1);
            let mut r = 0u32;
            let mut g = 0u32;
            let mut bl = 0u32;
            let mut cnt = 0u32;
            for k in lo..=hi {
                let c = scratch[k];
                r += (c >> 16) & 0xFF;
                g += (c >> 8) & 0xFF;
                bl += c & 0xFF;
                cnt += 1;
            }
            b.pixels[(y + i) * width + xx] = ((r / cnt) << 16) | ((g / cnt) << 8) | (bl / cnt);
        }
    }

    mark_dirty_rect(x, y, x1, y1);
}

/// Whether a point `(dx, dy)` lies inside a `w x h` rounded rectangle with the
/// given corner radius.
fn inside_rounded_rect(dx: usize, dy: usize, w: usize, h: usize, r: usize) -> bool {
    let in_top_left = dx < r && dy < r;
    let in_top_right = dx >= w - r && dy < r;
    let in_bottom_left = dx < r && dy >= h - r;
    let in_bottom_right = dx >= w - r && dy >= h - r;
    if !(in_top_left || in_top_right || in_bottom_left || in_bottom_right) {
        return true;
    }
    let (cx, cy) = if in_top_left {
        (r as i32 - 1 - dx as i32, r as i32 - 1 - dy as i32)
    } else if in_top_right {
        (dx as i32 - (w - r) as i32, r as i32 - 1 - dy as i32)
    } else if in_bottom_left {
        (r as i32 - 1 - dx as i32, dy as i32 - (h - r) as i32)
    } else {
        (dx as i32 - (w - r) as i32, dy as i32 - (h - r) as i32)
    };
    let rr = r as i32;
    cx * cx + cy * cy <= rr * rr
}

/// Fill a rounded rectangle with alpha blending and no specular highlight or
/// border (clean Windows 11-style surfaces).
pub fn fill_rounded_rect_alpha(x: usize, y: usize, w: usize, h: usize, radius: usize, color: u32, alpha: u8) {
    if w == 0 || h == 0 || alpha == 0 {
        return;
    }
    let r = radius.min(w / 2).min(h / 2);
    let mut buf = BACKBUFFER.lock();
    if let Some(b) = buf.as_mut() {
        let x1 = x.saturating_add(w).min(b.width);
        let y1 = y.saturating_add(h).min(b.height);
        for yy in y..y1 {
            let dy = yy - y;
            let row_idx = yy * b.width;
            for xx in x..x1 {
                let dx = xx - x;
                if !inside_rounded_rect(dx, dy, w, h, r) {
                    continue;
                }
                let idx = row_idx + xx;
                b.pixels[idx] = blend_color(b.pixels[idx], color, alpha);
            }
        }
        mark_dirty_rect(x, y, x1, y1);
    }
}

/// Render a centered boot splash screen with logo, progress bar, and status label.
pub fn draw_boot_splash(percent: usize, status: &str) {
    let (sw, sh) = screen_size();
    if sw == 0 || sh == 0 {
        return;
    }

    // 1. Sleek dark canvas background
    fill_rect(0, 0, sw, sh, rgb(0x0C, 0x0E, 0x18));

    let cx = sw / 2;
    let cy = (sh / 2).saturating_sub(30);

    // 2. Centered OS logo emblem (squircle badge)
    draw_drop_shadow(cx - 30, cy - 30, 60, 60, 16, 4);
    fill_rounded_rect_glass(cx - 30, cy - 30, 60, 60, 16, rgb(0x22, 0x25, 0x3A), 240, 0xFFFFFF, 100);
    let logo_w = text_width("OS");
    put_text(cx - logo_w / 2, cy - 8, "OS", rgb(0xFF, 0xFF, 0xFF));

    // 3. Progress Bar Capsule
    let bar_w = 220;
    let bar_h = 6;
    let bar_x = cx.saturating_sub(bar_w / 2);
    let bar_y = cy + 50;

    // Background track
    fill_rounded_rect_glass(bar_x, bar_y, bar_w, bar_h, 3, rgb(0x25, 0x27, 0x3C), 220, 0x000000, 0);

    // Filled progress
    let fill_w = (bar_w * percent.min(100)) / 100;
    if fill_w > 0 {
        fill_rounded_rect_glass(bar_x, bar_y, fill_w, bar_h, 3, rgb(0xEE, 0xF0, 0xFF), 255, 0xFFFFFF, 90);
    }

    // 4. Status subtitle
    let status_x = cx.saturating_sub(text_width(status) / 2);
    put_text(status_x, bar_y + 18, status, rgb(0x8A, 0x8E, 0xAA));

    // Flush immediately so the user sees real-time loading progress
    flush();

    // Brief visual delay so the progress bar animation is clearly visible.
    // A real hardware-timer wait, not a CPU-cycle spin loop — the same
    // duration regardless of how fast the host executes instructions (see
    // `interrupts::poll_delay_ms`).
    crate::interrupts::poll_delay_ms(250);
}


