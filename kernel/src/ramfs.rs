//! ramfs: an in-memory filesystem backed by an initrd image.
//!
//! The initrd is loaded by the bootloader as a module (a `&'static [u8]` in
//! HHDM memory). [`RamFs::new`] parses its simple archive format into a list of
//! named files; opening a file returns a slice straight into the initrd, so
//! reading is just a memory copy — no block device involved.

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use crate::vfs::{Filesystem, OpenFile};

/// The initrd archive format:
///
/// ```text
/// Header (16 bytes):
///     bytes  0..8    magic "INITRD01"
///     bytes  8..12   u32 file count
///     bytes 12..16   reserved (zeros)
/// Entry (48 bytes), repeated `count` times:
///     bytes  0..32   name (UTF-8, null-padded)
///     bytes 32..40   u64 offset of the file data (absolute)
///     bytes 40..48   u64 size of the file
/// File data follows the entries.
/// ```
const MAGIC: &[u8; 8] = b"INITRD01";
const HEADER_SIZE: usize = 16;
const ENTRY_SIZE: usize = 48;

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

/// An in-memory filesystem over an initrd image.
pub struct RamFs {
    files: Vec<(&'static str, &'static [u8])>,
}

impl RamFs {
    /// Parse `initrd` (the module bytes) into named files.
    pub fn new(initrd: &'static [u8]) -> RamFs {
        RamFs {
            files: parse(initrd),
        }
    }
}

impl Filesystem for RamFs {
    fn open(&self, path: &str) -> Option<OpenFile> {
        // ignore first slash
        let path = path.trim_start_matches('/');
        self.files
            .iter()
            .find(|(name, _)| name.trim_start_matches('/') == path)
            .map(|(_, data)| OpenFile::new(data.to_vec()))
    }

    fn list(&self, path: &str) -> Vec<(String, bool)> {
        // Flat archive: only the root has anything to list.
        if !path.is_empty() {
            return Vec::new();
        }
        // Initrd names carry a leading '/' (" /hello.txt"); strip it for the
        // UI. Everything here is a plain file.
        self.files
            .iter()
            .map(|(name, _)| (name.trim_start_matches('/').to_string(), false))
            .collect()
    }

    // Intentionally no `create`: the initrd is a static image baked into the
    // boot ISO, so the ramfs stays read-only. New files go to the FAT disk.
}

fn parse(initrd: &'static [u8]) -> Vec<(&'static str, &'static [u8])> {
    let mut files = Vec::new();
    if initrd.len() < HEADER_SIZE || &initrd[0..8] != MAGIC {
        return files;
    }
    let count = read_u32(&initrd[8..12]) as usize;
    for i in 0..count {
        let entry = HEADER_SIZE + i * ENTRY_SIZE;
        if entry + ENTRY_SIZE > initrd.len() {
            break;
        }
        let name_field = &initrd[entry..entry + 32];
        let name_len = name_field.iter().position(|&b| b == 0).unwrap_or(32);
        let name = core::str::from_utf8(&name_field[..name_len]).unwrap_or("");
        let data_off = read_u64(&initrd[entry + 32..entry + 40]) as usize;
        let size = read_u64(&initrd[entry + 40..entry + 48]) as usize;
        if data_off + size <= initrd.len() {
            files.push((name, &initrd[data_off..data_off + size]));
        }
    }
    files
}
