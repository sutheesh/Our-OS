#!/usr/bin/env python3
"""Generate the initrd image loaded by the kernel's ramfs.

Format (little-endian):

    Header (16 bytes):
        bytes  0..8    magic "INITRD01"
        bytes  8..12   u32 file count
        bytes 12..16   reserved (zeros)

    Entry (48 bytes), repeated `count` times:
        bytes  0..32   name (UTF-8, null-padded)
        bytes 32..40   u64 offset  (absolute byte offset of the data)
        bytes 40..48   u64 size     (file size in bytes)

    File data follows all entries.

The kernel's ramfs parses this and exposes each file by its name.
"""

import struct
import sys

MAGIC = b"INITRD01"


def build(files, out_path):
    header = MAGIC + struct.pack("<I", len(files)) + b"\x00" * 4
    data_offset = len(header) + len(files) * 48

    entries = b""
    data = b""
    for name, content in files:
        name_b = name.encode("utf-8")
        assert len(name_b) < 32, f"name too long: {name}"
        name_field = name_b + b"\x00" * (32 - len(name_b))
        entries += name_field + struct.pack("<QQ", data_offset + len(data), len(content))
        data += content

    with open(out_path, "wb") as f:
        f.write(header + entries + data)


def main():
    out = sys.argv[1] if len(sys.argv) > 1 else "initrd.img"
    files = [
        ("/hello.txt", b"Hello from the initrd filesystem!\n"),
        ("/numbers.txt", b"1, 2, 3, 4, 5\n"),
    ]
    build(files, out)
    print(f"wrote {out} ({len(files)} files)")


if __name__ == "__main__":
    main()
