//! Legacy PCI configuration-space access and enumeration.
//!
//! Classic PCI exposes a 256-byte config space per device through two I/O
//! ports: `CONFIG_ADDRESS` (0xCF8) selects the bus/device/function/register to
//! access, and `CONFIG_DATA` (0xCFC) transfers the 32-bit value. This is all
//! the network stack needs to find the e1000 NIC and read its MMIO BAR.

use crate::port;

const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;

/// A device on the PCI bus, identified by vendor/device id.
#[derive(Clone, Copy)]
pub struct PciDevice {
    pub bus: u8,
    pub slot: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
}

impl PciDevice {
    /// Read a 32-bit config-space register (offset need not be 4-aligned; the
    /// low 2 bits are ignored as the spec requires).
    pub fn read32(&self, offset: u8) -> u32 {
        unsafe {
            let addr = 0x8000_0000u32
                | ((self.bus as u32) << 16)
                | ((self.slot as u32) << 11)
                | ((self.func as u32) << 8)
                | (offset as u32 & 0xFC);
            port::outl(CONFIG_ADDRESS, addr);
            port::inl(CONFIG_DATA)
        }
    }

    /// Write a 32-bit config-space register.
    pub fn write32(&self, offset: u8, value: u32) {
        unsafe {
            let addr = 0x8000_0000u32
                | ((self.bus as u32) << 16)
                | ((self.slot as u32) << 11)
                | ((self.func as u32) << 8)
                | (offset as u32 & 0xFC);
            port::outl(CONFIG_ADDRESS, addr);
            port::outl(CONFIG_DATA, value);
        }
    }

    /// Read a 16-bit config-space register.
    pub fn read16(&self, offset: u8) -> u16 {
        let v = self.read32(offset & !3);
        (v >> ((offset & 3) * 8)) as u16
    }
}

/// Find the first device matching `vendor`/`device` by scanning the bus.
pub fn find(vendor: u16, device: u16) -> Option<PciDevice> {
    for bus in 0u8..=255 {
        for slot in 0u8..32 {
            for func in 0u8..8 {
                let probe = PciDevice { bus, slot, func, vendor: 0, device: 0 };
                let vid = probe.read16(0x00);
                if vid == 0xFFFF {
                    continue; // no device in this slot
                }
                let did = probe.read16(0x02);
                if vid == vendor && did == device {
                    return Some(PciDevice { bus, slot, func, vendor: vid, device: did });
                }
                // If function 0 is not multifunction, skip the rest of this slot.
                if func == 0 && probe.read16(0x0E) & 0x80 == 0 {
                    break;
                }
            }
        }
    }
    None
}
