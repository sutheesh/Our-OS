#!/usr/bin/env python3
"""Generate a small FAT16 disk image, for the ATA PIO + FAT driver.

Geometry:
    8192 sectors x 512 bytes = 4 MiB
    sectors_per_cluster = 1, reserved_sectors = 1, num_fats = 2
    root_entries = 512 (32 sectors), sectors_per_fat = 32

Contents:
    /FAT.TXT                     — root-level file
    /SUBDIR/NESTED.TXT           — file inside a subdirectory
    /Long File.txt               — file with a long name (LFN entry) whose
                                   short 8.3 alias is LONGFI~1.TXT
"""

import struct
import sys

SECTOR = 512
TOTAL_SECTORS = 8192
SPC = 1
RESERVED = 1
NUM_FATS = 2
ROOT_ENTRIES = 512
SPF = 32

CONTENT = b"Hello from the FAT filesystem!\n"
NESTED_CONTENT = b"Hello from a nested file!\n"
LONG_CONTENT = b"Hello from a long-named file!\n"

ATTR_ARCHIVE = 0x20
ATTR_DIR = 0x10
ATTR_LFN = 0x0F


def lfn_checksum(short_name):
    """The LFN checksum is computed over the 11-byte short name."""
    s = 0
    for b in short_name:
        s = ((s & 1) << 7) + (s >> 1) + b
        s &= 0xFF
    return s


def dir_entry(name, attr, first_cluster, size):
    """Build a 32-byte directory entry."""
    e = bytearray(32)
    e[0:11] = name
    e[11] = attr
    struct.pack_into("<H", e, 26, first_cluster)
    struct.pack_into("<I", e, 28, size)
    return e


def lfn_entry(long_name, short_name):
    """Build a single 32-byte LFN entry (name must fit in 13 UTF-16 chars)."""
    e = bytearray(32)
    chars = list(long_name)
    assert len(chars) <= 13, "LFN name too long for one entry"
    # First 5 chars.
    for i, ch in enumerate(chars[0:5]):
        struct.pack_into("<H", e, 1 + 2 * i, ord(ch))
    # Next 6 chars.
    for i, ch in enumerate(chars[5:11]):
        struct.pack_into("<H", e, 14 + 2 * i, ord(ch))
    # Final 2 chars.
    for i, ch in enumerate(chars[11:13]):
        struct.pack_into("<H", e, 28 + 2 * i, ord(ch))
    e[11] = ATTR_LFN
    e[13] = lfn_checksum(short_name)
    e[0] = 0x40 | 0x01  # last LFN entry, sequence number 1
    return e


def put(data, sector, offset, blob):
    """Write `blob` at an absolute (sector, offset) position."""
    off = sector * SECTOR + offset
    data[off:off + len(blob)] = blob


def build(out_path):
    img = bytearray(TOTAL_SECTORS * SECTOR)

    # ── Boot sector (BPB) ──────────────────────────────────────────────────────
    boot = bytearray(SECTOR)
    boot[0:3] = b"\xEB\x3C\x90"          # jump instruction
    boot[3:11] = b"MKFAT16 "             # OEM name
    struct.pack_into("<H", boot, 11, SECTOR)          # bytes per sector
    boot[13] = SPC                                    # sectors per cluster
    struct.pack_into("<H", boot, 14, RESERVED)        # reserved sectors
    boot[16] = NUM_FATS                               # number of FATs
    struct.pack_into("<H", boot, 17, ROOT_ENTRIES)    # root entry count
    struct.pack_into("<H", boot, 19, TOTAL_SECTORS)   # total sectors (16-bit)
    boot[21] = 0xF8                                   # media descriptor
    struct.pack_into("<H", boot, 22, SPF)             # sectors per FAT
    struct.pack_into("<H", boot, 24, 63)              # sectors per track
    struct.pack_into("<H", boot, 26, 16)              # number of heads
    struct.pack_into("<I", boot, 28, 0)               # hidden sectors
    struct.pack_into("<I", boot, 32, 0)               # total sectors (32-bit, unused)
    boot[36] = 0x80                                   # drive number
    boot[38] = 0x29                                   # extended boot signature
    struct.pack_into("<I", boot, 39, 0x12345678)      # volume id
    boot[43:54] = b"NO NAME    "                      # volume label
    boot[54:62] = b"FAT16   "                         # filesystem type
    boot[510:512] = b"\x55\xAA"                       # boot signature
    img[0:SECTOR] = boot

    root_dir = RESERVED + NUM_FATS * SPF                       # 65
    data_start = root_dir + (ROOT_ENTRIES * 32) // SECTOR      # 97

    # Cluster assignments (sectors_per_cluster = 1).
    CLUSTER_FAT_TXT = 2
    CLUSTER_SUBDIR = 3
    CLUSTER_NESTED = 4
    CLUSTER_LONG = 5

    # ── FAT tables ─────────────────────────────────────────────────────────────
    fat = bytearray(SPF * SECTOR)
    struct.pack_into("<H", fat, 0, 0xFFF8)   # cluster 0: media descriptor
    struct.pack_into("<H", fat, 2, 0xFFFF)   # cluster 1: reserved
    for c in (CLUSTER_FAT_TXT, CLUSTER_SUBDIR, CLUSTER_NESTED, CLUSTER_LONG):
        struct.pack_into("<H", fat, c * 2, 0xFFFF)  # each file is a single cluster
    for f in range(NUM_FATS):
        off = (RESERVED + f * SPF) * SECTOR
        img[off:off + len(fat)] = fat

    def data_off(cluster):
        return (data_start + (cluster - 2) * SPC) * SECTOR

    # ── File data ──────────────────────────────────────────────────────────────
    put(img, 0, data_off(CLUSTER_FAT_TXT), CONTENT)
    put(img, 0, data_off(CLUSTER_NESTED), NESTED_CONTENT)
    put(img, 0, data_off(CLUSTER_LONG), LONG_CONTENT)

    # ── SUBDIR cluster: `.`, `..`, NESTED.TXT ──────────────────────────────────
    subdir = bytearray(SECTOR)
    subdir[0:32] = dir_entry(b".          ", ATTR_DIR, CLUSTER_SUBDIR, 0)
    subdir[32:64] = dir_entry(b"..         ", ATTR_DIR, 0, 0)
    subdir[64:96] = dir_entry(b"NESTED  TXT", ATTR_ARCHIVE, CLUSTER_NESTED, len(NESTED_CONTENT))
    put(img, 0, data_off(CLUSTER_SUBDIR), subdir)

    # ── Root directory: FAT.TXT, SUBDIR, LFN entry, LONGFI~1.TXT ──────────────
    root = bytearray(ROOT_ENTRIES * 32)
    root[0:32] = dir_entry(b"FAT     TXT", ATTR_ARCHIVE, CLUSTER_FAT_TXT, len(CONTENT))
    root[32:64] = dir_entry(b"SUBDIR     ", ATTR_DIR, CLUSTER_SUBDIR, 0)
    root[64:96] = lfn_entry("Long File.txt", b"LONGFI~1TXT")
    root[96:128] = dir_entry(b"LONGFI~1TXT", ATTR_ARCHIVE, CLUSTER_LONG, len(LONG_CONTENT))
    put(img, 0, root_dir * SECTOR, root)

    with open(out_path, "wb") as f:
        f.write(img)
    print(f"wrote {out_path} ({TOTAL_SECTORS * SECTOR} bytes, FAT16)")


if __name__ == "__main__":
    build(sys.argv[1] if len(sys.argv) > 1 else "disk.img")
