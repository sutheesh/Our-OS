//! Intel 82540EM ("e1000") gigabit NIC driver.
//!
//! The card is found via PCI (vendor 0x8086, device 0x100E — QEMU's default
//! `e1000` model), its MMIO registers are mapped into a scratch virtual range,
//! and packet I/O is driven through two fixed-size descriptor rings of 2048-byte
//! buffers. Interrupts are deliberately left disabled: the single-threaded,
//! polled network stack calls [`Nic::receive`] directly, so there is no IRQ
//! handler to race with.
//!
//! # Notes
//!
//! - DMA buffers are individual 4 KiB frames from the frame allocator, so each
//!   descriptor gets a page-aligned, physically-contiguous 2048-byte region
//!   without needing a large contiguous allocation.
//! - The MMIO registers are mapped cacheable (the page tables currently set no
//!   PAT/PCD bits). That is fine under QEMU, but a real machine would want the
//!   BAR mapped write-combining/uncacheable.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::frame_allocator;
use crate::paging;

/// Intel 82540EM.
const VENDOR_INTEL: u16 = 0x8086;
const DEVICE_E1000: u16 = 0x100E;

/// Scratch virtual range for the NIC's MMIO registers (32 × 4 KiB = 128 KiB,
/// which covers the e1000's BAR0 window).
const MMIO_BASE: usize = 0xffff_ffff_9100_0000;
const MMIO_PAGES: usize = 32;

// Register offsets (32-bit, relative to BAR0).
const REG_CTRL: usize = 0x0000;
const REG_STATUS: usize = 0x0008;
const REG_EERD: usize = 0x0014;
const REG_IMC: usize = 0x00D8;
const REG_RCTL: usize = 0x0100;
const REG_TCTL: usize = 0x0400;
const REG_RDBAL: usize = 0x2800;
const REG_RDBAH: usize = 0x2804;
const REG_RDLEN: usize = 0x2808;
const REG_RDH: usize = 0x2810;
const REG_RDT: usize = 0x2818;
const REG_TDBAL: usize = 0x3800;
const REG_TDBAH: usize = 0x3804;
const REG_TDLEN: usize = 0x3808;
const REG_TDH: usize = 0x3810;
const REG_TDT: usize = 0x3818;
const REG_RAL: usize = 0x5400;
const REG_RAH: usize = 0x5404;

// CTRL / STATUS bits.
const CTRL_RST: u32 = 1 << 26;
const STATUS_LINK_UP: u32 = 1 << 1;

// RX control bits: enable, broadcast-accept, strip CRC (2048-byte buffers).
const RCTL_EN: u32 = 1 << 1;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_SECRC: u32 = 1 << 26;

// TX control bits: enable, pad short packets, collision threshold + distance.
const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TCTL_CT: u32 = 0x10 << 4;
const TCTL_COLD: u32 = 0x40 << 12;

// Descriptor ring geometry.
const DESC_COUNT: usize = 16;
const BUF_SIZE: usize = 2048;

/// MMIO base (virtual) once the BAR is mapped.
static MMIO: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
struct RxDesc {
    addr: u64,
    length: u16,
    checksum: u16,
    status: u8,
    errors: u8,
    special: u16,
}

#[repr(C)]
struct TxDesc {
    addr: u64,
    length: u16,
    cso: u8,
    cmd: u8,
    status: u8,
    css: u8,
    special: u16,
}

/// A running NIC: descriptor rings + their DMA buffers, plus cursors.
///
/// `Send`/`Sync` are sound here because the whole driver is single-threaded and
/// interrupts never touch it.
pub struct Nic {
    mac: [u8; 6],
    rx_desc: *mut RxDesc,
    rx_buf: [*mut u8; DESC_COUNT],
    rx_head: usize,
    tx_desc: *mut TxDesc,
    tx_buf: [*mut u8; DESC_COUNT],
    tx_head: usize,
}

unsafe impl Send for Nic {}
unsafe impl Sync for Nic {}

fn rd32(reg: usize) -> u32 {
    unsafe { core::ptr::read_volatile((MMIO.load(Ordering::Relaxed) as usize + reg) as *const u32) }
}

fn wr32(reg: usize, val: u32) {
    unsafe { core::ptr::write_volatile((MMIO.load(Ordering::Relaxed) as usize + reg) as *mut u32, val) }
}

/// Read a 16-bit word from the EEPROM (used to fetch the MAC address).
fn eeprom_read(addr: u8) -> u16 {
    wr32(REG_EERD, 1 | ((addr as u32) << 8));
    for _ in 0..100_000 {
        if rd32(REG_EERD) & 0x02 != 0 {
            return (rd32(REG_EERD) >> 16) as u16;
        }
        core::hint::spin_loop();
    }
    0
}

/// Allocate `DESC_COUNT` page-aligned 2048-byte DMA buffers.
fn alloc_bufs() -> Option<[usize; DESC_COUNT]> {
    let mut phys = [0usize; DESC_COUNT];
    for slot in phys.iter_mut() {
        *slot = frame_allocator::alloc_frame()?;
    }
    Some(phys)
}

/// Probe PCI, map the BAR, reset the device and bring up the RX/TX rings.
pub fn init() -> Option<Nic> {
    let dev = crate::pci::find(VENDOR_INTEL, DEVICE_E1000)?;
    crate::serial_println!(
        "[net] e1000 {:04x}:{:04x} at {:02x}:{:02x}.{}",
        dev.vendor,
        dev.device,
        dev.bus,
        dev.slot,
        dev.func
    );

    // BAR0 holds the MMIO register base (bit 0 = 0 means memory space).
    let bar0 = dev.read32(0x10);
    let bar_phys = (bar0 & 0xFFFF_FFF0) as usize;
    if bar_phys == 0 {
        return None;
    }

    // Enable memory space (bit 1) and bus mastering (bit 2).
    dev.write32(0x04, dev.read32(0x04) | 0x06);

    // Map the BAR window into the scratch range.
    for i in 0..MMIO_PAGES {
        if !paging::map_page(MMIO_BASE + i * 4096, bar_phys + i * 4096) {
            return None;
        }
    }
    MMIO.store(MMIO_BASE as u64, Ordering::Relaxed);

    // Mask all interrupts (we poll).
    wr32(REG_IMC, 0xFFFF_FFFF);

    // Reset the device and wait for the reset bit to clear.
    wr32(REG_CTRL, rd32(REG_CTRL) | CTRL_RST);
    for _ in 0..1_000_000 {
        if rd32(REG_CTRL) & CTRL_RST == 0 {
            break;
        }
        core::hint::spin_loop();
    }

    // MAC address. QEMU pre-populates the receive-address registers with the
    // NIC's MAC after reset, so read those first; fall back to the EEPROM for
    // real hardware where RAL/RAH start out empty.
    let ral = rd32(REG_RAL);
    let rah = rd32(REG_RAH);
    let mut mac = [
        ral as u8,
        (ral >> 8) as u8,
        (ral >> 16) as u8,
        (ral >> 24) as u8,
        rah as u8,
        (rah >> 8) as u8,
    ];
    if mac == [0; 6] {
        let w0 = eeprom_read(0);
        let w1 = eeprom_read(1);
        let w2 = eeprom_read(2);
        mac = [
            w0 as u8,
            (w0 >> 8) as u8,
            w1 as u8,
            (w1 >> 8) as u8,
            w2 as u8,
            (w2 >> 8) as u8,
        ];
    }
    if mac == [0; 6] {
        // Neither RAL/RAH nor the EEPROM yielded a MAC (a fresh emulation or a
        // wiped card). Fall back to a locally-administered unicast address so
        // TX/RX filtering still works — perfectly fine behind NAT.
        mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    }

    // ── RX ring ──
    let rx_desc_phys = frame_allocator::alloc_frame()?;
    let rx_buf_phys = alloc_bufs()?;
    let rx_desc = frame_allocator::phys_to_virt(rx_desc_phys) as *mut RxDesc;
    for i in 0..DESC_COUNT {
        unsafe {
            (*rx_desc.add(i)).addr = rx_buf_phys[i] as u64;
            (*rx_desc.add(i)).status = 0;
        }
    }
    wr32(REG_RDBAL, rx_desc_phys as u32);
    wr32(REG_RDBAH, 0);
    wr32(REG_RDLEN, (DESC_COUNT * core::mem::size_of::<RxDesc>()) as u32);
    wr32(REG_RDH, 0);
    wr32(REG_RDT, (DESC_COUNT - 1) as u32);
    wr32(REG_RCTL, RCTL_EN | RCTL_BAM | RCTL_SECRC);

    // ── TX ring ──
    let tx_desc_phys = frame_allocator::alloc_frame()?;
    let tx_buf_phys = alloc_bufs()?;
    let tx_desc = frame_allocator::phys_to_virt(tx_desc_phys) as *mut TxDesc;
    for i in 0..DESC_COUNT {
        unsafe {
            (*tx_desc.add(i)).addr = tx_buf_phys[i] as u64;
            (*tx_desc.add(i)).cmd = 0;
            (*tx_desc.add(i)).status = 1; // ready to reuse
        }
    }
    wr32(REG_TDBAL, tx_desc_phys as u32);
    wr32(REG_TDBAH, 0);
    wr32(REG_TDLEN, (DESC_COUNT * core::mem::size_of::<TxDesc>()) as u32);
    wr32(REG_TDH, 0);
    wr32(REG_TDT, 0);
    wr32(REG_TCTL, TCTL_EN | TCTL_PSP | TCTL_CT | TCTL_COLD);

    // Program our unicast MAC into the receive address registers.
    let ral = mac[0] as u32 | (mac[1] as u32) << 8 | (mac[2] as u32) << 16 | (mac[3] as u32) << 24;
    let rah = mac[4] as u32 | (mac[5] as u32) << 8 | (1 << 31); // address-valid bit
    wr32(REG_RAL, ral);
    wr32(REG_RAH, rah);

    let mut rx_buf = [core::ptr::null_mut::<u8>(); DESC_COUNT];
    let mut tx_buf = [core::ptr::null_mut::<u8>(); DESC_COUNT];
    for i in 0..DESC_COUNT {
        rx_buf[i] = frame_allocator::phys_to_virt(rx_buf_phys[i]) as *mut u8;
        tx_buf[i] = frame_allocator::phys_to_virt(tx_buf_phys[i]) as *mut u8;
    }

    // VirtualBox (and real hardware) take a moment for the link to negotiate;
    // QEMU reports it up instantly. Stricter emulations drop packets sent
    // before link-up, so wait for it (bounded, up to 2 s at 100 Hz) before the
    // caller starts DHCP.
    let link_start = crate::interrupts::ticks();
    while crate::interrupts::ticks().saturating_sub(link_start) < 200 {
        if rd32(REG_STATUS) & STATUS_LINK_UP != 0 {
            break;
        }
        core::hint::spin_loop();
    }

    let link = if rd32(REG_STATUS) & STATUS_LINK_UP != 0 { "up" } else { "down" };
    crate::serial_println!(
        "[net] e1000 MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, link {}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], link
    );

    Some(Nic {
        mac,
        rx_desc,
        rx_buf,
        rx_head: 0,
        tx_desc,
        tx_buf,
        tx_head: 0,
    })
}

impl Nic {
    /// This NIC's MAC address.
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// Whether the link is currently up (negotiated).
    pub fn link_up(&self) -> bool {
        rd32(REG_STATUS) & STATUS_LINK_UP != 0
    }

    /// Send one Ethernet frame (synchronously — waits for the NIC to finish).
    pub fn send(&mut self, data: &[u8]) -> bool {
        if data.is_empty() || data.len() > BUF_SIZE {
            return false;
        }
        let idx = self.tx_head;
        let desc = unsafe { &mut *self.tx_desc.add(idx) };
        // Wait for the previous use of this descriptor to complete.
        for _ in 0..1_000_000 {
            unsafe {
                if (*self.tx_desc.add(idx)).status & 1 != 0 {
                    break;
                }
            }
            core::hint::spin_loop();
        }
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), self.tx_buf[idx], data.len());
        }
        desc.length = data.len() as u16;
        desc.cmd = 0x0B; // EOP | IFCS | RS
        desc.status = 0;
        self.tx_head = (self.tx_head + 1) % DESC_COUNT;
        wr32(REG_TDT, self.tx_head as u32);

        // Wait for the descriptor-done bit.
        for _ in 0..1_000_000 {
            unsafe {
                if (*self.tx_desc.add(idx)).status & 1 != 0 {
                    return true;
                }
            }
            core::hint::spin_loop();
        }
        false
    }

    /// Receive one Ethernet frame into `out`, returning its length, or `None`
    /// if no frame is pending.
    pub fn receive(&mut self, out: &mut [u8]) -> Option<usize> {
        let idx = self.rx_head;
        let desc = unsafe { &mut *self.rx_desc.add(idx) };
        if desc.status & 1 == 0 {
            return None; // descriptor not done yet
        }
        let len = (desc.length as usize).min(BUF_SIZE);
        let n = len.min(out.len());
        unsafe {
            core::ptr::copy_nonoverlapping(self.rx_buf[idx], out.as_mut_ptr(), n);
        }
        desc.status = 0;
        self.rx_head = (idx + 1) % DESC_COUNT;
        wr32(REG_RDT, idx as u32);
        Some(n)
    }
}
