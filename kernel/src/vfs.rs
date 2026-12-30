//! Virtual filesystem (VFS) layer.
//!
//! A thin `Filesystem` trait sits in front of concrete formats so they plug in
//! uniformly. [`OpenFile`] owns a copy of the file's contents (read eagerly on
//! open) and tracks a read offset; the global open-file table maps file
//! descriptors (returned by [`open`]) to open files. The `open`/`read`/`close`
//! syscalls (in `syscall.rs`) route here.
//!
//! Multiple filesystems can be mounted; [`open`] asks each in mount order and
//! the first one that recognizes the path wins. This is a deliberately simple
//! stand-in for real path/mount resolution — enough to show ramfs and FAT
//! coexisting behind one trait.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

/// An open file: its contents plus a read offset.
///
/// The contents are read eagerly on open and stored here, so a single
/// representation works for both in-memory (ramfs) and on-disk (FAT) formats.
/// (A real kernel would page files in lazily; this is fine for small files.)
pub struct OpenFile {
    data: Vec<u8>,
    offset: usize,
}

impl OpenFile {
    /// Create a handle over `data`, positioned at the start.
    pub fn new(data: Vec<u8>) -> OpenFile {
        OpenFile { data, offset: 0 }
    }

    /// Read up to `buf.len()` bytes at the current offset, advancing it.
    /// Returns the number of bytes read (0 at end of file).
    pub fn read(&mut self, buf: &mut [u8]) -> usize {
        let start = self.offset.min(self.data.len());
        let available = &self.data[start..];
        let n = available.len().min(buf.len());
        buf[..n].copy_from_slice(&available[..n]);
        self.offset += n;
        n
    }
}

/// A filesystem format. Implementations return an [`OpenFile`] whose contents
/// have been read from the format's backing storage (memory or disk).
pub trait Filesystem: Send + Sync {
    /// Open the file at `path`, or return `None` if it doesn't exist.
    fn open(&self, path: &str) -> Option<OpenFile>;

    /// List the entries of the directory at `path` (`""` = root) as
    /// `(name, is_dir)`, in no particular order. Read-only or flat formats
    /// return an empty list for any non-root path by default.
    fn list(&self, _path: &str) -> Vec<(String, bool)> {
        Vec::new()
    }

    /// Create a new entry (file or directory) at the root. Returns `false`
    /// when the format is read-only, the name is taken, or the name doesn't
    /// fit the format's naming rules.
    fn create(&self, _name: &str, _is_dir: bool) -> bool {
        false
    }

    /// Rename `old` to `new` within the directory at `dir_path` (`""` =
    /// root). Returns `false` when the format is read-only, `new` is
    /// already taken, or either name is invalid.
    fn rename(&self, _dir_path: &str, _old: &str, _new: &str) -> bool {
        false
    }

    // save file
    fn write(&self, _path: &str, _data: &[u8]) -> bool {
        false
    }
}

/// The mounted filesystems, in mount order.
static FS: Mutex<Vec<Box<dyn Filesystem>>> = Mutex::new(Vec::new());

/// The global open-file table, indexed by file descriptor.
static OPEN_FILES: Mutex<Vec<Option<OpenFile>>> = Mutex::new(Vec::new());

/// Mount a filesystem (later mounts are checked after earlier ones).
pub fn mount(fs: Box<dyn Filesystem>) {
    FS.lock().push(fs);
}

/// List the root, merged across every mounted filesystem, each entry tagged
/// with the index of the mount it came from. The File Explorer needs that
/// index to know which mount to act on later — open, navigate into, rename —
/// for a given row, since a merged root can mix entries from several mounts.
pub fn list() -> Vec<(String, bool, usize)> {
    let mut out = Vec::new();
    let fss = FS.lock();
    for (i, fs) in fss.iter().enumerate() {
        out.extend(fs.list("").into_iter().map(|(name, is_dir)| (name, is_dir, i)));
    }
    out
}

/// List the directory at `path` within mount `mount`. Used once the File
/// Explorer has navigated into a specific mount's subdirectory tree, where
/// the merged, try-every-mount view `list()` gives isn't meaningful anymore.
pub fn list_at(mount: usize, path: &str) -> Vec<(String, bool, usize)> {
    let fss = FS.lock();
    match fss.get(mount) {
        Some(fs) => fs
            .list(path)
            .into_iter()
            .map(|(name, is_dir)| (name, is_dir, mount))
            .collect(),
        None => Vec::new(),
    }
}

/// Create an entry on the *most recently mounted* writable filesystem — the
/// FAT disk is mounted after the read-only initrd ramfs, so new folders and
/// files land on the persistent disk rather than vanishing on reboot.
/// Returns `false` if no mount could create it (read-only, name taken, or
/// an invalid name).
pub fn create(name: &str, is_dir: bool) -> bool {
    let fss = FS.lock();
    fss.iter().rev().any(|fs| fs.create(name, is_dir))
}

/// Rename `old` to `new` inside `dir_path` on the given mount.
pub fn rename_at(mount: usize, dir_path: &str, old: &str, new: &str) -> bool {
    let fss = FS.lock();
    match fss.get(mount) {
        Some(fs) => fs.rename(dir_path, old, new),
        None => false,
    }
}

pub fn write_at(mount: usize, path: &str, data: &[u8]) -> bool {
    let fss = FS.lock();
    fss.get(mount).is_some_and(|fs| fs.write(path, data))
}

// save new file
pub fn write_new(name: &str, data: &[u8]) -> Option<usize> {
    let fss = FS.lock();
    (0..fss.len()).rev().find(|&i| fss[i].write(name, data))
}

/// Open `path`, returning a file descriptor for later `read`/`close` calls.
/// Asks each mounted filesystem in order; the first match wins. This is the
/// merged-root open — used before any File Explorer navigation.
pub fn open(path: &str) -> Option<usize> {
    let file = {
        let fss = FS.lock();
        let mut found = None;
        for fs in fss.iter() {
            if let Some(file) = fs.open(path) {
                found = Some(file);
                break;
            }
        }
        found
    }?;
    Some(insert_open_file(file))
}

// read whole file
pub fn read_all_at(mount: usize, path: &str) -> Option<Vec<u8>> {
    let fss = FS.lock();
    Some(fss.get(mount)?.open(path)?.data)
}

/// Insert a freshly-opened file into the descriptor table, reusing a
/// closed slot if one is free.
fn insert_open_file(file: OpenFile) -> usize {
    let mut table = OPEN_FILES.lock();
    match table.iter().position(|slot| slot.is_none()) {
        Some(fd) => {
            table[fd] = Some(file);
            fd
        }
        None => {
            table.push(Some(file));
            table.len() - 1
        }
    }
}

/// Read from file descriptor `fd` into `buf`, advancing its offset.
/// Returns the number of bytes read, or `None` for a bad descriptor.
pub fn read(fd: usize, buf: &mut [u8]) -> Option<usize> {
    let mut table = OPEN_FILES.lock();
    let file = table.get_mut(fd)?.as_mut()?;
    Some(file.read(buf))
}

/// Close file descriptor `fd`, freeing its table slot.
/// Returns `false` if `fd` was not open.
pub fn close(fd: usize) -> bool {
    let mut table = OPEN_FILES.lock();
    match table.get_mut(fd) {
        Some(slot) if slot.is_some() => {
            *slot = None;
            true
        }
        _ => false,
    }
}
