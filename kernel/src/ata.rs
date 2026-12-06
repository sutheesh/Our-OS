//! ATA (IDE) PIO block device driver.
//!
//! The simplest possible disk driver: polling programmed I/O over the legacy
//! primary ATA bus (ports 0x1F0–0x1F7). It reads and writes 512-byte sectors
//! using 28-bit LBA. It is slow and busy-waits, but that's fine — the goal is
//! to move data, not to be fast.
//!
//! The [`BlockDevice`] trait abstracts the driver so a faster virtio-blk
//! implementation can slot in behind the same FAT filesystem later.

use crate::port::{inb, inw, outb, outw};

// Legacy primary ATA bus ports.
const DATA: u16 = 0x1F0;
const SECTOR_COUNT: u16 = 0x1F2;
const LBA_LOW: u16 = 0x1F3;
const LBA_MID: u16 = 0x1F4;
const LBA_HIGH: u16 = 0x1F5;
const DRIVE: u16 = 0x1F6;
const STATUS: u16 = 0x1F7;
const COMMAND: u16 = 0x1F7;

// Status register bits.
const ERR: u8 = 1 << 0;
const DRQ: u8 = 1 << 3;
const BSY: u8 = 1 << 7;

// Commands.
const CMD_READ_SECTORS: u8 = 0x20;
const CMD_WRITE_SECTORS: u8 = 0x30;

/// A sector-sized buffer.
pub type Sector = [u8; 512];

/// A block device: reads/writes fixed-size sectors.
pub trait BlockDevice: Send + Sync {
    /// Read the 512-byte sector at `lba` into `buf`. Returns success.
    fn read_sector(&self, lba: u32, buf: &mut Sector) -> bool;
    /// Write `buf` to the 512-byte sector at `lba`. Returns success.
    fn write_sector(&self, lba: u32, buf: &Sector) -> bool;
}

/// The primary ATA bus, master drive (QEMU's `-hda`).
pub struct AtaDrive;

impl AtaDrive {
    /// The primary master drive.
    pub const fn primary() -> AtaDrive {
        AtaDrive
    }
}

/// Poll the status register, waiting for BSY to clear. Returns the status once
/// BSY is clear, or 0xFF on timeout (no device / stuck busy).
unsafe fn wait_ready() -> u8 {
    for _ in 0..10_000 {
        let status = unsafe { inb(STATUS) };
        if status & BSY == 0 {
            return status;
        }
        core::hint::spin_loop();
    }
    0xFF
}

impl BlockDevice for AtaDrive {
    fn read_sector(&self, lba: u32, buf: &mut Sector) -> bool {
        unsafe {
            // Select the master drive, LBA mode, top 4 bits of the LBA.
            outb(DRIVE, 0xE0 | ((lba >> 24) & 0x0F) as u8);
            outb(SECTOR_COUNT, 1);
            outb(LBA_LOW, lba as u8);
            outb(LBA_MID, (lba >> 8) as u8);
            outb(LBA_HIGH, (lba >> 16) as u8);
            outb(COMMAND, CMD_READ_SECTORS);

            // Wait for the drive to become ready (BSY clear).
            let status = wait_ready();
            if status == 0xFF || status & ERR != 0 || status & DRQ == 0 {
                return false;
            }

            // Read 256 words (one sector).
            for chunk in buf.chunks_exact_mut(2) {
                let word = inw(DATA);
                chunk[0] = word as u8;
                chunk[1] = (word >> 8) as u8;
            }
            true
        }
    }

    fn write_sector(&self, lba: u32, buf: &Sector) -> bool {
        unsafe {
            outb(DRIVE, 0xE0 | ((lba >> 24) & 0x0F) as u8);
            outb(SECTOR_COUNT, 1);
            outb(LBA_LOW, lba as u8);
            outb(LBA_MID, (lba >> 8) as u8);
            outb(LBA_HIGH, (lba >> 16) as u8);
            outb(COMMAND, CMD_WRITE_SECTORS);

            let status = wait_ready();
            if status == 0xFF || status & ERR != 0 || status & DRQ == 0 {
                return false;
            }

            // Write 256 words (one sector).
            for chunk in buf.chunks_exact(2) {
                outw(DATA, u16::from_le_bytes([chunk[0], chunk[1]]));
            }

            // Wait for the write to flush (BSY clears again).
            let status = wait_ready();
            status != 0xFF && status & ERR == 0
        }
    }
}
