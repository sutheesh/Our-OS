# Our OS

A from-scratch **x86-64 operating system** written in Rust: a `no_std` kernel, a
ring-3 user program, a virtual filesystem with real storage drivers, and a
software-rendered GUI — all booted by [Limine](https://limine-bootproject.org/)
and running in QEMU (or VirtualBox).

```
●  Our OS   Desktop   File  Edit  View  Window  Help           Sun Aug 16   3:42 PM
┌──────────────────────────────────────────────────────────────────────────────┐
│                                                                              │
│                            ( desktop wallpaper )                             │
│                                                                              │
└──────────────────────────────────────────────────────────────────────────────┘
           ⌾   📁   ⌨   📝   ⚙   🧮   ⓘ
                ( macOS-style dock )
```

The shell is a macOS-inspired layout — a top **menu bar** (app name, File/Edit/
View menus, live clock + date from the CMOS RTC, dark/light toggle) and a bottom
**dock** (Launchpad launcher + app icons) — with a Windows 11-style window
manager, acrylic blur, and an anti-aliased proportional font (Inter).

---

## Features (built up in phases)

| Phase | What it adds |
|------:|--------------|
| 0 / 1 | Boot via Limine, COM1 serial output, linear-framebuffer text console |
| 2 / 3 | GDT/TSS (ring-3 segments, RSP0), IDT, remapped 8259 PIC, PIT timer, PS/2 keyboard, `syscall`/`sysret` |
| 4     | Physical frame allocator, 16 MiB heap, custom 4 KiB paging (CR3 switch) |
| 5     | Cooperative async executor (`spawn`, `Sleep` futures, task-completion hooks) |
| 6 / 7 | Virtual filesystem, initrd-backed ramfs, FAT16 over ATA PIO, ring-3 ELF loader + user program |
| 8     | PS/2 mouse, software back buffer, compositor, macOS dock + menu bar, dark/light themes, Inter font, selectable wallpaper gallery (gradients, solids, embedded bitmaps) |

---

## Building

### Prerequisites

- **Rust nightly** (`rustup`) — the build uses `-Z build-std` and `-Z json-target-spec`
- **cargo**, **make**, **git**
- **python3** — generates the FAT disk and initrd images (no third-party deps)
- **xorriso** — assembles the bootable ISO
- **qemu-system-x86_64** — runs the OS
- *(optional)* **Pillow** (`pip install pillow`) — only needed to *regenerate* the font atlas

> The bootloader itself is cloned automatically by `make iso` into `limine/`.

### Targets

```sh
make build     # compile the kernel ELF
make user      # compile the ring-3 user program
make initrd    # generate initrd.img  (mkinitrd.py)
make disk      # generate disk.img    (mkfat.py)
make iso       # build + user + initrd + clone Limine → assemble os.iso
make run       # iso + disk, then boot in QEMU (serial → stdio)
make debug     # like run, but frozen at start, waiting for LLDB on :1234
make clean     # remove build output and generated images
```

Typical workflow:

```sh
make run        # build everything and boot
```

Debug workflow (two terminals):

```sh
# terminal 1
make debug

# terminal 2
lldb
(lldb) gdb-remote 1234
```

---

## Boot flow

1. **Limine** loads the kernel ELF into the higher half (`0xffffffff80000000`),
   along with two modules: the ring-3 `user` ELF and the `initrd` image. It
   provides the framebuffer, memory map, and HHDM offset.
2. **`kernel_main`** initialises serial → framebuffer → frame allocator → heap →
   back buffer → paging (replaces Limine's page tables) → GDT/IDT/PIC/PIT →
   keyboard → syscall/sysret path.
3. The **ramfs** (from `initrd`) and **FAT16** (from the ATA `disk.img`) are
   mounted on the VFS.
4. The kernel **drops to ring 3** and runs the `user` ELF, which opens/reads
   files via `syscall` and exits.
5. Back in ring 0, the **compositor** starts and the main loop runs forever:

```
drain keyboard → handle mouse → composite frame → flush → run ready tasks → halt
```

---

## Architecture

### Memory

- **Higher Half Direct Map (HHDM)** from Limine maps all physical RAM at a fixed
  offset, so `virt = hhdm_offset + phys`.
- The kernel is linked at **`0xffffffff80000000`** (the topmost 2 GiB).
- The user program is linked in the lower half at **`0x400000`**.
- **4 KiB paging**; the kernel builds its own page tables and switches CR3.
- A **16 MiB heap** (global `linked_list_allocator`) backs `Box`/`Vec`/`String`.
- Physical memory is managed by a **frame allocator** (free-list threaded through
  the free frames themselves).

### Interrupts

- The **8259 PIC** is remapped (master `0x20`, slave `0x28`); the local APIC is
  disabled so the legacy PIC path drives interrupts.
- **PIT** at 100 Hz drives the tick counter and wakes async `Sleep` futures.
- IRQ0 → timer, IRQ1 → keyboard, IRQ12 (via slave) → PS/2 mouse.
- A page-fault handler reports faulting address/error code.

### System calls (`syscall` / `sysret`)

The kernel configures `EFER.SCE`, `STAR`, `LSTAR`, and `FMASK`, and uses
`swapgs` for a per-CPU scratch area. All user pointer arguments are validated
against the canonical user half before being dereferenced.

| # | Name | Args | Purpose |
|--:|------|------|---------|
| 1 | `write` | fd, buf, len | echo bytes to serial + framebuffer |
| 2 | `exit`  | code | leave user mode |
| 3 | `open`  | path, path_len | open a VFS file |
| 4 | `read`  | fd, buf, len | read from a VFS file |
| 5 | `close` | fd | close a descriptor |
| 6 | `win_create` | &{x,y,w,h} | create a compositor window |
| 7 | `win_fill` | &{id,x,y,w,h,color} | fill a window rectangle |

### GUI

- The compositor renders into a software **back buffer** (one 0xRRGGBB `u32` per
  pixel) and blits it to the real framebuffer each frame — no flicker.
- **Acrylic blur** is a separable box blur over the region behind translucent
  surfaces (dock, menu bar, windows).
- Text uses a pre-rendered **anti-aliased, proportional glyph atlas** (see
  *Fonts* below).
- Light and dark palettes are switched at runtime from the menu bar.

---

## Core files

### `kernel/src/`

| File | Responsibility |
|------|----------------|
| `main.rs` | `kernel_main` entry point; Limine requests; boot sequence; main loop |
| `serial.rs` | COM1 serial output (`serial_println!`) |
| `port.rs` | x86 I/O-port helpers (`inb`/`outb`/`inw`/`outw`) |
| `framebuffer.rs` | Framebuffer text console + GUI back buffer, primitives, blur, glyph rendering, boot splash |
| `font_atlas.rs` | Generated anti-aliased Inter glyph atlas (data + advances) |
| `gdt.rs` | GDT + TSS: kernel/user segments, RSP0, double-fault IST |
| `interrupts.rs` | IDT, PIC remap, PIT, timer/keyboard/mouse/page-fault handlers |
| `apic.rs` | Disables the local APIC so the 8259 PIC path is used |
| `keyboard.rs` | PS/2 keyboard: scancode set 1 → ASCII, echo ring buffer, async keypress futures |
| `mouse.rs` | PS/2 mouse (IRQ12): 3-button packet parsing, cursor position |
| `heap.rs` | Global heap allocator (16 MiB) |
| `frame_allocator.rs` | Physical 4 KiB frame allocator |
| `paging.rs` | Custom page tables, map/unmap/translate, CR3 switch |
| `rtc.rs` | CMOS real-time clock (date/time for the menu bar) |
| `syscall.rs` | `syscall`/`sysret` path, register preservation, syscall dispatch |
| `user.rs` | Ring-3 ELF loader (maps the user program and its stack) |
| `task.rs` | Cooperative async executor (`spawn`, `Sleep`, wake hooks) |
| `vfs.rs` | Filesystem trait + mount table + file descriptors |
| `ramfs.rs` | Initrd-backed in-memory filesystem |
| `fat.rs` | FAT16 filesystem driver (reads the ATA disk) |
| `ata.rs` | ATA PIO block driver (primary IDE drive) |
| `compositor.rs` | Window manager: menu bar, dock, Launchpad, windows, themes |

### `user/`

A standalone `no_std` crate compiled as a freestanding ELF and loaded into ring 3.
`user/src/main.rs` opens files from the ramfs and FAT disk, prints their
contents, and exits — demonstrating the syscall ABI end to end.

### Tooling scripts

| Script | Purpose |
|--------|---------|
| `mkfont.py` | Renders `fonts/Inter.ttf` into `kernel/src/font_atlas.rs` (needs Pillow) |
| `mkfat.py` | Generates a 4 MiB FAT16 `disk.img` with sample files |
| `mkinitrd.py` | Generates the `initrd.img` ramfs image |
| `mkwallpapers.py` | Generates the embedded BMP wallpapers in `kernel/src/wallpapers/` (pure stdlib) |

---

## Fonts & licensing

The UI uses **Inter** (SIL Open Font License), pre-rasterized at build time into
`kernel/src/font_atlas.rs`. The atlas is committed so a fresh checkout builds
without Pillow; regenerate it only when changing the font or size:

```sh
python3 mkfont.py fonts/Inter.ttf 18
```

---

## Known limitations

- Software rendering only (no GPU) — blur is downsampled/box blur and animations
  are kept minimal.
- Single core; the scheduler is cooperative (async), not preemptive.
- `FAT16`/`ATA` support root-level **creation** (File Explorer → right-click → New Folder / New File, persisted to `disk.img`), but not file-content writes yet.
- The shell's menu labels (File/Edit/View) are visual only — no dropdown menus yet.
- `kernel/.cargo/config.toml` contains a **machine-specific absolute path** to
  `kernel/linker.ld`; update it if you move the project.
- System call surface is intentionally minimal (file I/O + two windowing calls).

## Roadmap

- [ ] Working File/Edit/View dropdown menus
- [ ] Custom wallpaper images loaded from the FAT disk
- [ ] Preemptive multitasking (multiple processes)
- [ ] FAT file-content writes (open → edit → save)
- [ ] Window minimize-to-dock animations and hover magnification
- [ ] More fonts / UI scale, accent-color picker
