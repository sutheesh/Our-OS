# =============================================================================
# Makefile for the OS kernel (Phase 0 + 1)
# Targets: build | iso | run | debug | clean
# =============================================================================

# Paths
KERNEL_DIR   := kernel
# kernel/ is a workspace member, so cargo emits artifacts into the
# workspace-root target/ directory, not kernel/target/.
TARGET_DIR   := target/x86_64-unknown-none/release
KERNEL_ELF   := $(TARGET_DIR)/kernel
# user/ is a standalone crate (its own workspace), so it builds into user/target/.
USER_DIR     := user
USER_ELF     := $(USER_DIR)/target/x86_64-unknown-none/release/user
# The initrd image loaded as a ramfs module.
INITRD_IMG   := initrd.img
# The FAT disk image attached to QEMU as the primary IDE drive.
DISK_IMG     := disk.img
ISO_DIR      := iso_root
ISO_IMAGE    := os.iso
LIMINE_DIR   := limine

# QEMU settings
QEMU         := qemu-system-x86_64
QEMU_FLAGS   := \
    -M pc \
    -m 256M \
    -cdrom $(ISO_IMAGE) \
    -boot d \
    -drive file=$(DISK_IMG),format=raw,if=ide,index=0 \
    -nic user,model=e1000 \
    -serial stdio \
    -no-reboot \
    -no-shutdown

# Cargo / Rust settings — add rustup to PATH. `.` is the POSIX spelling of
# `source`, which dash (make's /bin/sh on Debian/Ubuntu) does not have.
CARGO        := if [ -f "$$HOME/.cargo/env" ]; then . "$$HOME/.cargo/env"; fi; cargo
CARGO_FLAGS  := --release \
    -Z build-std=core,alloc,compiler_builtins \
    -Z build-std-features=compiler-builtins-mem \
    -Z json-target-spec

.PHONY: all build user initrd disk iso run debug clean limine

# Default target
all: iso

# ── 1. Build the kernel ELF ───────────────────────────────────────────────────
build:
	@echo "==> Building kernel ELF..."
	cd $(KERNEL_DIR) && $(CARGO) build $(CARGO_FLAGS)
	@echo "==> Kernel ELF: $(KERNEL_ELF)"

# ── 1b. Build the ring-3 user program ─────────────────────────────────────────
user:
	@echo "==> Building user program..."
	cd $(USER_DIR) && $(CARGO) build --release \
	    -Z build-std=core,compiler_builtins \
	    -Z build-std-features=compiler-builtins-mem \
	    -Z json-target-spec
	@echo "==> User ELF: $(USER_ELF)"

# ── 1c. Generate the initrd image (ramfs) ────────────────────────────────────
initrd:
	@echo "==> Generating initrd..."
	python3 mkinitrd.py $(INITRD_IMG)

# ── 1d. Generate the FAT disk image ───────────────────────────────────────────
disk:
	@echo "==> Generating FAT disk image..."
	python3 mkfat.py $(DISK_IMG)

# ── 2. Clone / update Limine if the directory is absent ──────────────────────
limine:
	@if [ ! -d "$(LIMINE_DIR)/.git" ]; then \
	    echo "==> Cloning Limine..."; \
    git clone https://github.com/limine-bootloader/limine.git \
        --branch=v11.x-binary --depth=1 $(LIMINE_DIR); \
	fi
	@$(MAKE) -C $(LIMINE_DIR) 2>/dev/null || true

# ── 3. Assemble the bootable ISO ──────────────────────────────────────────────
iso: build user initrd limine
	@echo "==> Building ISO image..."
	@rm -rf $(ISO_DIR)
	@mkdir -p $(ISO_DIR)/boot/limine
	@mkdir -p $(ISO_DIR)/EFI/BOOT
	@cp $(KERNEL_ELF)            $(ISO_DIR)/kernel
	@cp $(USER_ELF)              $(ISO_DIR)/user
	@cp $(INITRD_IMG)            $(ISO_DIR)/initrd
	@cp limine.conf              $(ISO_DIR)/boot/limine/limine.conf
	@cp $(LIMINE_DIR)/limine-bios.sys      $(ISO_DIR)/boot/limine/
	@cp $(LIMINE_DIR)/limine-bios-cd.bin   $(ISO_DIR)/boot/limine/
	@cp $(LIMINE_DIR)/limine-uefi-cd.bin   $(ISO_DIR)/boot/limine/
	@cp $(LIMINE_DIR)/BOOTX64.EFI          $(ISO_DIR)/EFI/BOOT/ 2>/dev/null || true
	xorriso -as mkisofs \
	    -b boot/limine/limine-bios-cd.bin \
	    -no-emul-boot \
	    -boot-load-size 4 \
	    -boot-info-table \
	    --efi-boot boot/limine/limine-uefi-cd.bin \
	    -efi-boot-part \
	    --efi-boot-image \
	    --protective-msdos-label \
	    $(ISO_DIR) -o $(ISO_IMAGE) 2>&1 | tail -5
	@$(LIMINE_DIR)/limine bios-install $(ISO_IMAGE) 2>/dev/null || true
	@echo "==> ISO ready: $(ISO_IMAGE)"

# ── 4. Boot the ISO in QEMU ──────────────────────────────────────────────────
run: iso disk
	@echo "==> Booting in QEMU (serial → stdio, Ctrl-A X to quit)..."
	$(QEMU) $(QEMU_FLAGS)

# ── 5. Debug: freeze at start, wait for LLDB ─────────────────────────────────
# Usage:
#   make debug              (in one terminal)
#   lldb                    (in another)
#   (lldb) gdb-remote 1234
debug: iso disk
	@echo "==> Debug mode: QEMU frozen. Connect LLDB with 'gdb-remote 1234'."
	$(QEMU) $(QEMU_FLAGS) -s -S

# ── 6. Clean ──────────────────────────────────────────────────────────────────
clean:
	cd $(KERNEL_DIR) && $(CARGO) clean
	cd $(USER_DIR) && $(CARGO) clean
	@rm -rf $(ISO_DIR) $(ISO_IMAGE) $(INITRD_IMG) $(DISK_IMG)
	@echo "==> Cleaned."
