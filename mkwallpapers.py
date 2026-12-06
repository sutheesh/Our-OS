#!/usr/bin/env python3
"""Generate the embedded BMP wallpapers for the OS.

Pure stdlib (no Pillow needed). Writes 24-bit uncompressed BMPs — the only
format the kernel's `wallpapers.rs` decodes — into kernel/src/wallpapers/,
where they're embedded into the kernel with include_bytes!.

Usage: python3 mkwallpapers.py
"""

import math
import struct
import sys

W, H = 1280, 800
OUT_DIR = "kernel/src/wallpapers"


def lerp(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(3))


def clamp255(v):
    return max(0, min(255, int(v)))


def write_bmp(path, pixels):
    """`pixels` is a list of H rows, each W `(r, g, b)` tuples, top-down."""
    row_bytes = W * 3
    pad = (4 - row_bytes % 4) % 4
    data = bytearray()
    for y in range(H - 1, -1, -1):  # BMP rows are stored bottom-up
        for r, g, b in pixels[y]:
            data += bytes((b, g, r))
        data += b"\x00" * pad
    header = struct.pack("<2sIHHI", b"BM", 54 + len(data), 0, 0, 54)
    header += struct.pack("<IiiHHIIiiII", 40, W, H, 1, 24, 0, len(data), 2835, 2835, 0, 0)
    with open(path, "wb") as f:
        f.write(header + data)
    print(f"wrote {path} ({W}x{H}, {len(data)} bytes)")


# ── 1. Sunset Peaks: gradient sky + sun + two mountain ridges ────────────────
def build_sunset():
    sky_top = (26, 16, 64)
    sky_mid = (196, 92, 66)
    sky_bot = (252, 196, 118)
    sun_c = (255, 224, 150)
    back_ridge = (44, 30, 78)
    front_ridge = (24, 16, 48)

    def sky(y):
        t = y / (H - 1)
        if t < 0.5:
            return lerp(sky_top, sky_mid, t * 2)
        return lerp(sky_mid, sky_bot, (t - 0.5) * 2)

    def ridge(points):
        """points: [(x, height_from_bottom)]. Returns per-row (x0, x1) spans."""
        spans = [None] * H
        for i in range(len(points) - 1):
            x1, h1 = points[i]
            x2, h2 = points[i + 1]
            steps = max(abs(x2 - x1), 1)
            for s in range(steps + 1):
                t = s / steps
                x = max(0, min(W - 1, int(x1 + (x2 - x1) * t)))
                h = h1 + (h2 - h1) * t
                for y in range(max(0, int(H - h)), H):
                    if spans[y] is None:
                        spans[y] = [x, x]
                    else:
                        spans[y][0] = min(spans[y][0], x)
                        spans[y][1] = max(spans[y][1], x)
        return spans

    back = ridge([(0, 150), (300, 420), (620, 210), (900, 500), (1280, 260)])
    front = ridge([(0, 90), (240, 340), (520, 160), (760, 430), (1040, 220), (1280, 100)])

    rows = []
    for y in range(H):
        row = []
        # Soft-edge sun disc.
        sun_cx, sun_cy, sun_r, sun_soft = 900, 430, 95, 26
        for x in range(W):
            d = math.hypot(x - sun_cx, y - sun_cy)
            t = (d - (sun_r - sun_soft)) / max(sun_soft, 1)
            a = 1.0 if t <= 0 else (0.0 if t >= 1 else 1.0 - t)
            c = sky(y)
            if a > 0:
                c = tuple(int(c[i] + (sun_c[i] - c[i]) * a) for i in range(3))
            row.append(c)
        # Back ridge.
        if back[y]:
            x0, x1 = back[y]
            for x in range(x0, x1 + 1):
                row[x] = back_ridge
        # Front ridge.
        if front[y]:
            x0, x1 = front[y]
            for x in range(x0, x1 + 1):
                row[x] = front_ridge
        rows.append(row)
    return rows


# ── 2. Aurora: dark night base + additive sine bands + stars ─────────────────
def build_aurora():
    base_top = (5, 9, 20)
    base_bot = (12, 18, 36)
    # (center_y, width, x_freq, phase, r, g, b)
    bands = [
        (320, 170, 0.011, 0.0, 70, 255, 150),
        (500, 190, 0.008, 2.1, 150, 90, 255),
        (660, 160, 0.014, 4.0, 40, 220, 200),
    ]

    def base(y):
        return lerp(base_top, base_bot, y / (H - 1))

    def pixel(x, y):
        r, g, b = base(y)
        for yc, wd, freq, phase, cr, cg, cb in bands:
            env = math.exp(-(((y - yc) / wd) ** 2))
            if env < 0.01:
                continue
            wave = 0.5 + 0.5 * math.sin(x * freq + phase)
            r += env * wave * cr
            g += env * wave * cg
            b += env * wave * cb
        if y < 220 and ((x * 37 + y * 61) % 997) < 4:
            r += 200
            g += 200
            b += 200
        return (clamp255(r), clamp255(g), clamp255(b))

    rows = []
    for y in range(H):
        rows.append([pixel(x, y) for x in range(W)])
    return rows


def main():
    write_bmp(f"{OUT_DIR}/sunset.bmp", build_sunset())
    write_bmp(f"{OUT_DIR}/aurora.bmp", build_aurora())
    # A few sample pixels for the kernel-side host test.
    s = build_sunset()
    a = build_aurora()
    print("test pixels (top-left, bottom-left, mid):")
    print("  sunset:", s[0][0], s[799][0], s[430][640])
    print("  aurora:", a[0][0], a[750][640], a[400][100])


if __name__ == "__main__":
    main()
