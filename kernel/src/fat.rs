//! FAT16 filesystem: reads files and directories, creates new root-level
//! files and directories, and saves file contents.
//!
//! Parses the boot-sector BPB, walks directory entries to find files and
//! subdirectories, and follows FAT cluster chains to read their contents.
//! Writes go through the same [`BlockDevice`] (the ATA PIO driver), so the
//! format is decoupled from the disk hardware. Creation is deliberately
//! minimal: it allocates a free root-directory slot (and, for directories, a
//! free cluster) and writes the 32-byte entry — enough for the File Explorer's
//! "New Folder / New File". Saving replaces a file's whole contents.
//!
//! Scope: FAT16 only (16-bit FAT entries, no FAT12 1.5-byte packing, no
//! FAT32). Long file names (LFN) are *skipped* when scanning directories — we
//! match files by their 8.3 short name, but a directory containing LFN entries
//! is still parsed correctly.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::ata::BlockDevice;
use crate::vfs::{Filesystem, OpenFile};

/// End-of-chain marker (and above) for a 16-bit FAT entry.
const FAT_EOC: u32 = 0xFFF8;

/// Boot-sector signature (last two bytes of sector 0).
const BOOT_SIGNATURE: [u8; 2] = [0x55, 0xAA];

/// A parsed FAT16 volume.
pub struct Fat {
    disk: Box<dyn BlockDevice>,
    valid: bool,
    bytes_per_sector: u32,
    sectors_per_cluster: u32,
    fat_start: u32,
    num_fats: u32,
    sectors_per_fat: u32,
    root_dir_start: u32,
    root_dir_sectors: u32,
    data_start: u32,
    total_sectors: u32,
}

/// One parsed directory entry: its 8.3 name, attributes, and location.
struct DirEntry {
    first_cluster: u32,
    size: u32,
    is_dir: bool,
}

impl Fat {
    /// Parse the volume in `disk`. Call [`is_valid`](Self::is_valid) to check
    /// the boot signature (e.g. whether a disk is actually attached).
    pub fn new(disk: Box<dyn BlockDevice>) -> Fat {
        let mut boot = [0u8; 512];
        let read_ok = disk.read_sector(0, &mut boot);

        let bytes_per_sector = u16::from_le_bytes([boot[11], boot[12]]) as u32;
        let sectors_per_cluster = boot[13] as u32;
        let reserved_sectors = u16::from_le_bytes([boot[14], boot[15]]) as u32;
        let num_fats = boot[16] as u32;
        let root_entry_count = u16::from_le_bytes([boot[17], boot[18]]) as u32;
        let sectors_per_fat = u16::from_le_bytes([boot[22], boot[23]]) as u32;
        // Total sectors: 16-bit field, falling back to the 32-bit field.
        let total_sectors = {
            let s16 = u16::from_le_bytes([boot[19], boot[20]]) as u32;
            if s16 != 0 {
                s16
            } else {
                u32::from_le_bytes([boot[32], boot[33], boot[34], boot[35]])
            }
        };

        let fat_start = reserved_sectors;
        let root_dir_start = fat_start + num_fats * sectors_per_fat;
        // Guard against a failed boot-sector read (bytes_per_sector == 0).
        let root_dir_sectors = if bytes_per_sector == 0 {
            0
        } else {
            (root_entry_count * 32).div_ceil(bytes_per_sector)
        };
        let data_start = root_dir_start + root_dir_sectors;

        let valid = read_ok
            && bytes_per_sector == 512
            && boot[510] == BOOT_SIGNATURE[0]
            && boot[511] == BOOT_SIGNATURE[1];

        Fat {
            disk,
            valid,
            bytes_per_sector,
            sectors_per_cluster,
            fat_start,
            num_fats,
            sectors_per_fat,
            root_dir_start,
            root_dir_sectors,
            data_start,
            total_sectors,
        }
    }

    /// Whether a valid FAT volume was read (boot signature present).
    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// Read the FAT entry (next cluster) for `cluster`.
    fn next_cluster(&self, cluster: u32) -> u32 {
        let offset = self.fat_start * self.bytes_per_sector + cluster * 2;
        let sector = offset / 512;
        let byte = (offset % 512) as usize;
        let mut buf = [0u8; 512];
        if !self.disk.read_sector(sector, &mut buf) || byte + 2 > 512 {
            return FAT_EOC;
        }
        u16::from_le_bytes([buf[byte], buf[byte + 1]]) as u32
    }

    /// Write a 16-bit FAT entry, mirroring it to every FAT copy so the
    /// backup stays consistent.
    fn write_fat_entry(&self, cluster: u32, value: u16) -> bool {
        let fat_bytes = self.sectors_per_fat * self.bytes_per_sector;
        for fat in 0..self.num_fats {
            let offset = self.fat_start * self.bytes_per_sector + fat * fat_bytes + cluster * 2;
            let sector = offset / self.bytes_per_sector;
            let byte = (offset % self.bytes_per_sector) as usize;
            let mut buf = [0u8; 512];
            if !self.disk.read_sector(sector, &mut buf) || byte + 2 > 512 {
                return false;
            }
            buf[byte] = value as u8;
            buf[byte + 1] = (value >> 8) as u8;
            if !self.disk.write_sector(sector, &buf) {
                return false;
            }
        }
        true
    }

    /// Number of usable data clusters (cluster 2 is the first data cluster).
    fn cluster_count(&self) -> u32 {
        self.total_sectors
            .saturating_sub(self.data_start)
            .checked_div(self.sectors_per_cluster.max(1))
            .unwrap_or(0)
    }

    /// Find a free cluster (FAT entry 0x0000), or `None` if the disk is full.
    fn find_free_cluster(&self) -> Option<u32> {
        self.find_free_clusters(1)?.pop()
    }

    fn find_free_clusters(&self, n: usize) -> Option<Vec<u32>> {
        let free: Vec<u32> = (2..self.cluster_count() + 2)
            .filter(|&c| self.next_cluster(c) == 0)
            .take(n)
            .collect();
        (free.len() == n).then_some(free)
    }

    // write data and link it
    fn write_chain(&self, clusters: &[u32], data: &[u8]) -> bool {
        let per_cluster = self.sectors_per_cluster as usize;
        for (i, chunk) in data.chunks(512).enumerate() {
            let mut sector = [0u8; 512];
            sector[..chunk.len()].copy_from_slice(chunk);
            let first = self.data_start + (clusters[i / per_cluster] - 2) * self.sectors_per_cluster;
            if !self.disk.write_sector(first + (i % per_cluster) as u32, &sector) {
                return false;
            }
        }
        clusters.iter().enumerate().all(|(i, &c)| {
            let next = clusters.get(i + 1).map_or(0xFFFF, |&n| n as u16);
            self.write_fat_entry(c, next)
        })
    }

    // all clusters in file
    fn chain(&self, first: u32) -> Vec<u32> {
        let max = self.cluster_count();
        let mut out = Vec::new();
        let mut cluster = first;
        // stop endless loops
        while cluster >= 2 && cluster < max + 2 && out.len() < max as usize {
            out.push(cluster);
            cluster = self.next_cluster(cluster);
        }
        out
    }

    // add . and ..
    fn init_dir_cluster(&self, cluster: u32) -> bool {
        let first_sector = self.data_start + (cluster - 2) * self.sectors_per_cluster;
        let mut sector = [0u8; 512];
        sector[..32].copy_from_slice(&dir_entry(b".          ", 0x10, cluster));
        sector[32..64].copy_from_slice(&dir_entry(b"..         ", 0x10, 0));
        if !self.disk.write_sector(first_sector, &sector) {
            return false;
        }
        let zeros = [0u8; 512];
        (1..self.sectors_per_cluster).all(|s| self.disk.write_sector(first_sector + s, &zeros))
    }

    /// Byte offset of a free 32-byte slot in the root directory (an 0x00
    /// end marker or an 0xE5 deleted entry), or `None` if it's full.
    fn find_free_root_slot(&self) -> Option<u32> {
        let root = self.read_dir(None);
        for (i, entry) in root.chunks_exact(32).enumerate() {
            if entry[0] == 0x00 || entry[0] == 0xE5 {
                return Some((i * 32) as u32);
            }
        }
        None
    }

    /// Write a 32-byte directory entry at a byte offset into the root
    /// directory region.
    fn write_root_entry(&self, offset: u32, entry: &[u8; 32]) -> bool {
        let abs = self.root_dir_start * self.bytes_per_sector + offset;
        let sector = abs / self.bytes_per_sector;
        let byte = (abs % self.bytes_per_sector) as usize;
        let mut buf = [0u8; 512];
        if !self.disk.read_sector(sector, &mut buf) || byte + 32 > 512 {
            return false;
        }
        buf[byte..byte + 32].copy_from_slice(entry);
        self.disk.write_sector(sector, &buf)
    }

    /// Resolve the absolute sector and in-sector byte offset for byte
    /// `offset` within a directory — the root region if `dir` is `None`, or
    /// a subdirectory's cluster chain if `Some`. Generalizes
    /// `write_root_entry`'s addressing (root-only) to either case, needed
    /// for [`rename`](Self::rename) to write into a subdirectory. Returns
    /// `None` if `offset` runs past the end of the chain.
    fn dir_offset_to_sector(&self, dir: Option<u32>, offset: u32) -> Option<(u32, usize)> {
        match dir {
            None => {
                let abs = self.root_dir_start * self.bytes_per_sector + offset;
                Some((abs / self.bytes_per_sector, (abs % self.bytes_per_sector) as usize))
            }
            Some(start) => {
                let cluster_bytes = self.bytes_per_sector * self.sectors_per_cluster;
                let mut cluster = start;
                let mut remaining = offset;
                while remaining >= cluster_bytes {
                    cluster = self.next_cluster(cluster);
                    if cluster < 2 || cluster >= FAT_EOC {
                        return None;
                    }
                    remaining -= cluster_bytes;
                }
                let first_sector = self.data_start + (cluster - 2) * self.sectors_per_cluster;
                let sector = first_sector + remaining / self.bytes_per_sector;
                Some((sector, (remaining % self.bytes_per_sector) as usize))
            }
        }
    }

    /// Write a 32-byte directory entry at a byte offset into the directory
    /// `dir` (root if `None`) — the subdirectory-aware counterpart to
    /// `write_root_entry`.
    fn write_dir_entry(&self, dir: Option<u32>, offset: u32, entry: &[u8; 32]) -> bool {
        let Some((sector, byte)) = self.dir_offset_to_sector(dir, offset) else {
            return false;
        };
        if byte + 32 > self.bytes_per_sector as usize {
            return false;
        }
        let mut buf = [0u8; 512];
        if !self.disk.read_sector(sector, &mut buf) {
            return false;
        }
        buf[byte..byte + 32].copy_from_slice(entry);
        self.disk.write_sector(sector, &buf)
    }

    /// Byte offset of the entry named `name` within directory `dir` (root if
    /// `None`), or `None` if it isn't there.
    fn find_entry_offset(&self, dir: Option<u32>, name: &[u8; 11]) -> Option<u32> {
        let entries = self.read_dir(dir);
        for (i, entry) in entries.chunks_exact(32).enumerate() {
            if entry[0] == 0x00 {
                break;
            }
            if entry[0] == 0xE5 {
                continue;
            }
            let attr = entry[11];
            if attr & 0x0F == 0x0F || attr & 0x08 != 0 {
                continue;
            }
            if &entry[0..11] == name {
                return Some((i * 32) as u32);
            }
        }
        None
    }

    /// Read one cluster's worth of bytes into `out` (assumes `out` is large enough).
    fn read_cluster(&self, cluster: u32, out: &mut [u8]) {
        let first_sector = self.data_start + (cluster - 2) * self.sectors_per_cluster;
        let mut sector = [0u8; 512];
        for s in 0..self.sectors_per_cluster {
            if self.disk.read_sector(first_sector + s, &mut sector) {
                let start = s as usize * self.bytes_per_sector as usize;
                let end = (start + self.bytes_per_sector as usize).min(out.len());
                out[start..end].copy_from_slice(&sector[..end - start]);
            } else {
                break;
            }
        }
    }

    /// Read the whole file starting at `first_cluster`, up to `size` bytes.
    /// `None` if it doesn't fit in memory.
    fn read_file(&self, first_cluster: u32, size: u32) -> Option<Vec<u8>> {
        let cluster_bytes = self.bytes_per_sector as usize * self.sectors_per_cluster as usize;
        let mut data = Vec::new();
        data.try_reserve_exact(size as usize).ok()?;
        let mut cluster = first_cluster;
        let mut remaining = size as usize;
        let mut cluster_buf = alloc::vec![0u8; cluster_bytes];
        while cluster >= 2 && cluster < FAT_EOC && remaining > 0 {
            self.read_cluster(cluster, &mut cluster_buf);
            let take = remaining.min(cluster_bytes);
            data.extend_from_slice(&cluster_buf[..take]);
            remaining -= take;
            cluster = self.next_cluster(cluster);
        }
        Some(data)
    }

    /// Read a directory's raw bytes: the root directory if `dir` is `None`,
    /// otherwise the full cluster chain starting at `dir` (subdirectories have
    /// a 0-byte size in their entry, so we walk clusters until end-of-chain).
    fn read_dir(&self, dir: Option<u32>) -> Vec<u8> {
        match dir {
            None => {
                let mut data = Vec::new();
                let mut sector = [0u8; 512];
                for s in 0..self.root_dir_sectors {
                    if self.disk.read_sector(self.root_dir_start + s, &mut sector) {
                        data.extend_from_slice(&sector);
                    } else {
                        break;
                    }
                }
                data
            }
            Some(start) => {
                let cluster_bytes =
                    self.bytes_per_sector as usize * self.sectors_per_cluster as usize;
                let mut data = Vec::new();
                let mut cluster = start;
                let mut buf = alloc::vec![0u8; cluster_bytes];
                while cluster >= 2 && cluster < FAT_EOC {
                    self.read_cluster(cluster, &mut buf);
                    data.extend_from_slice(&buf);
                    cluster = self.next_cluster(cluster);
                }
                data
            }
        }
    }

    /// Scan a directory's 32-byte entries for `name`, skipping deleted, volume
    /// label, and long-file-name (0x0F attribute) entries. Returns the entry's
    /// metadata on a match, or `None` once the directory ends (a 0x00 marker).
    fn scan_dir(&self, entries: &[u8], name: &[u8; 11]) -> Option<DirEntry> {
        for entry in entries.chunks_exact(32) {
            if entry[0] == 0x00 {
                // No more entries in this directory.
                return None;
            }
            if entry[0] == 0xE5 {
                // Deleted entry.
                continue;
            }
            let attr = entry[11];
            if attr & 0x0F == 0x0F {
                // Long file name entry; skip (we match by short name).
                continue;
            }
            if attr & 0x08 != 0 {
                // Volume label; skip.
                continue;
            }
            if &entry[0..11] == name {
                let first_cluster = u16::from_le_bytes([entry[26], entry[27]]) as u32;
                let size = u32::from_le_bytes([entry[28], entry[29], entry[30], entry[31]]);
                return Some(DirEntry {
                    first_cluster,
                    size,
                    is_dir: attr & 0x10 != 0,
                });
            }
        }
        None
    }

    /// Look up `name` in the directory `dir` (`None` = root).
    fn lookup(&self, name: &[u8; 11], dir: Option<u32>) -> Option<DirEntry> {
        let entries = self.read_dir(dir);
        self.scan_dir(&entries, name)
    }

    /// Resolve a slash-separated path (`""` = root) to the directory it
    /// names: `Some(None)` for the root, `Some(Some(cluster))` for a
    /// subdirectory. `None` means the path doesn't exist or names something
    /// that isn't a directory.
    fn resolve_dir(&self, path: &str) -> Option<Option<u32>> {
        let mut dir: Option<u32> = None;
        for component in path.split('/').filter(|c| !c.is_empty()) {
            let name = to_8_3(component)?;
            let entry = self.lookup(&name, dir)?;
            if !entry.is_dir {
                return None;
            }
            dir = Some(entry.first_cluster);
        }
        Some(dir)
    }
}

fn dir_entry(name: &[u8; 11], attr: u8, cluster: u32) -> [u8; 32] {
    let mut entry = [0u8; 32];
    entry[..11].copy_from_slice(name);
    entry[11] = attr;
    entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    entry
}

/// Decode an 8.3 directory-entry name into "BASE.EXT" (uppercase, as stored
/// on disk). Trailing padding spaces are trimmed.
fn short_name(entry: &[u8]) -> String {
    let mut name = String::new();
    for &c in &entry[0..8] {
        if c == b' ' {
            break;
        }
        name.push(c as char);
    }
    if entry[8] != b' ' {
        name.push('.');
        for &c in &entry[8..11] {
            if c == b' ' {
                break;
            }
            name.push(c as char);
        }
    }
    name
}

impl Filesystem for Fat {
    fn list(&self, path: &str) -> Vec<(String, bool)> {
        let Some(dir) = self.resolve_dir(path) else {
            return Vec::new();
        };
        let raw = self.read_dir(dir);
        let mut out = Vec::new();
        for entry in raw.chunks_exact(32) {
            if entry[0] == 0x00 {
                // End of the directory.
                break;
            }
            if entry[0] == 0xE5 {
                // Deleted entry.
                continue;
            }
            let attr = entry[11];
            if attr & 0x0F == 0x0F || attr & 0x08 != 0 {
                // Long-file-name entry or volume label: not a real file.
                continue;
            }
            // Every subdirectory (never the root) physically contains "."
            // and ".." entries pointing at itself and its parent. The File
            // Explorer already has its own synthetic ".." row for
            // navigating up, so these would otherwise show up as confusing
            // duplicate/pointless entries in the listing.
            let name = short_name(entry);
            if name == "." || name == ".." {
                continue;
            }
            out.push((name, attr & 0x10 != 0));
        }
        out
    }

    fn create(&self, name: &str, is_dir: bool) -> bool {
        if !self.valid {
            return false;
        }
        let Some(short) = to_8_3(name) else {
            return false;
        };
        // Reject a name that's already in use (as a file or directory).
        if self.lookup(&short, None).is_some() {
            return false;
        }

        // check for space
        let Some(slot) = self.find_free_root_slot() else {
            return false;
        };

        // empty file
        if !is_dir {
            return self.write_root_entry(slot, &dir_entry(&short, 0x20, 0));
        }

        let Some(cluster) = self.find_free_cluster() else {
            return false;
        };
        let ok = self.write_fat_entry(cluster, 0xFFFF)
            && self.init_dir_cluster(cluster)
            && self.write_root_entry(slot, &dir_entry(&short, 0x10, cluster));
        if !ok {
            // free it
            self.write_fat_entry(cluster, 0);
        }
        ok
    }

    fn open(&self, path: &str) -> Option<OpenFile> {
        // Split the path into components; empty components (from leading or
        // doubled '/') are dropped.
        let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        if components.is_empty() {
            return None;
        }

        // Walk each component. The last one must be a file; everything before
        // it must be a directory, whose cluster chain becomes the next lookup
        // scope.
        let mut dir: Option<u32> = None;
        let last = components.len() - 1;
        for (i, component) in components.iter().enumerate() {
            let name = to_8_3(component)?;
            let entry = self.lookup(&name, dir)?;
            if i == last {
                if entry.is_dir {
                    return None;
                }
                return self.read_file(entry.first_cluster, entry.size).map(OpenFile::new);
            }
            if !entry.is_dir {
                // A non-directory appears in the middle of the path.
                return None;
            }
            dir = Some(entry.first_cluster);
        }
        None
    }

    fn rename(&self, dir_path: &str, old: &str, new: &str) -> bool {
        if !self.valid {
            return false;
        }
        let Some(dir) = self.resolve_dir(dir_path) else {
            return false;
        };
        let Some(old_short) = to_8_3(old) else {
            return false;
        };
        let Some(new_short) = to_8_3(new) else {
            return false;
        };
        // Reject a new name that collides with something else already
        // there (renaming to your own current name is a harmless no-op).
        if old_short != new_short && self.lookup(&new_short, dir).is_some() {
            return false;
        }
        let Some(offset) = self.find_entry_offset(dir, &old_short) else {
            return false;
        };
        // Read the existing 32-byte entry back so only its name field
        // changes — attributes, cluster, and size all carry over untouched.
        let entries = self.read_dir(dir);
        let start = offset as usize;
        let Some(slice) = entries.get(start..start + 32) else {
            return false;
        };
        let mut entry = [0u8; 32];
        entry.copy_from_slice(slice);
        entry[..11].copy_from_slice(&new_short);
        self.write_dir_entry(dir, offset, &entry)
    }

    fn write(&self, path: &str, data: &[u8]) -> bool {
        if !self.valid || self.sectors_per_cluster == 0 {
            return false;
        }
        let (dir_path, name) = path.rsplit_once('/').unwrap_or(("", path));
        let Some(dir) = self.resolve_dir(dir_path) else {
            return false;
        };
        let Some(short) = to_8_3(name) else {
            return false;
        };

        let cluster_bytes = (self.bytes_per_sector * self.sectors_per_cluster) as usize;
        let Some(new) = self.find_free_clusters(data.len().div_ceil(cluster_bytes)) else {
            return false;
        };

        // new files go in root
        if self.find_entry_offset(dir, &short).is_none()
            && (dir.is_some() || !self.create(name, false))
        {
            return false;
        }
        let Some(offset) = self.find_entry_offset(dir, &short) else {
            return false;
        };
        let start = offset as usize;
        let mut entry = [0u8; 32];
        entry.copy_from_slice(&self.read_dir(dir)[start..start + 32]);
        // folder or read-only
        if entry[11] & 0x11 != 0 {
            return false;
        }
        let old = u16::from_le_bytes([entry[26], entry[27]]) as u32;

        // SWITCH TO NEW DATA LAST
        entry[26..28].copy_from_slice(&(new.first().map_or(0, |&c| c as u16)).to_le_bytes());
        entry[28..32].copy_from_slice(&(data.len() as u32).to_le_bytes());
        let ok = self.write_chain(&new, data) && self.write_dir_entry(dir, offset, &entry);

        let unused = if ok { self.chain(old) } else { new };
        for cluster in unused {
            self.write_fat_entry(cluster, 0);
        }
        ok
    }
}

/// Convert a single path component into an 8.3 FAT directory entry name.
/// Case is folded to uppercase, as FAT 8.3 names are stored.
fn to_8_3(component: &str) -> Option<[u8; 11]> {
    if component.is_empty() {
        return None;
    }
    let (base, ext) = match component.split_once('.') {
        Some((b, e)) => (b, Some(e)),
        None => (component, None),
    };
    // Guard against `.` / `..` and names that don't fit 8.3.
    if base.is_empty() || base.len() > 8 {
        return None;
    }
    if let Some(e) = ext {
        if e.is_empty() || e.len() > 3 {
            return None;
        }
    }

    let mut out = [b' '; 11];
    for (i, c) in base.bytes().enumerate() {
        out[i] = c.to_ascii_uppercase();
    }
    if let Some(e) = ext {
        for (i, c) in e.bytes().enumerate() {
            out[8 + i] = c.to_ascii_uppercase();
        }
    }
    Some(out)
}
