//! syscall/sysret fast system-call path.
//!
//! This wires up the x86-64 fast system call machinery:
//!
//! * **EFER.SCE** enables `syscall`/`sysret`.
//! * **STAR** holds the segment selectors: kernel CS/SS in `[47:32]`, and the
//!   `sysret` user base in `[63:48]` (sysret computes SS = base+8, CS = base+16).
//! * **LSTAR** is the kernel entry point for `syscall`.
//! * **FMASK** clears IF (so syscalls run with interrupts off) and DF (the C
//!   ABI requires a cleared direction flag).
//!
//! `swapgs` flips the GS base between user and kernel on entry/exit: in kernel
//! mode GS points at [`PER_CPU`], so `gs:[0]` is the saved user stack pointer.
//! Ring-3 entry/exit itself — launching a process and retiring it on `exit`
//! — belongs to the scheduler now (see `process.rs`); this module only
//! dispatches the syscall itself, with interrupts off for its duration.
//!
//! # Register preservation
//!
//! The syscall ABI promises the user program that only `rax` (the return value),
//! `rcx` (user RIP), and `r11` (user RFLAGS) change across a `syscall`; every
//! other register is preserved. But [`syscall_handler`] is an ordinary function
//! that may clobber any caller-saved register, and the entry trampoline itself
//! rearranges `rdi`/`rsi`/`rdx` into the sysv64 argument slots. The entry point
//! therefore saves and restores `rdi`/`rsi`/`rdx`/`r8`/`r9`/`r10` around the
//! call, on top of the `rcx`/`r11` it must restore for `sysretq`.

use core::arch::naked_asm;
use core::mem::size_of;
use core::sync::atomic::{AtomicUsize, Ordering};

// ── MSR addresses ─────────────────────────────────────────────────────────────

const IA32_EFER: u32 = 0xC000_0080;
const IA32_STAR: u32 = 0xC000_0081;
const IA32_LSTAR: u32 = 0xC000_0082;
const IA32_FMASK: u32 = 0xC000_0084;
const IA32_GS_BASE: u32 = 0xC000_0101;
const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;

// ── Syscall numbers (must match the user program) ─────────────────────────────

const SYS_WRITE: u64 = 1;
const SYS_EXIT: u64 = 2;
const SYS_OPEN: u64 = 3;
const SYS_READ: u64 = 4;
const SYS_CLOSE: u64 = 5;
const SYS_WIN_CREATE: u64 = 6;
const SYS_WIN_FILL: u64 = 7;

/// A per-CPU scratch area. In kernel mode the GS base points here, so `gs:[0]`
/// is `user_rsp` — where syscall entry stashes the user's stack pointer before
/// switching to the kernel syscall stack.
#[repr(C)]
struct PerCpu {
    user_rsp: u64,
}

static mut PER_CPU: PerCpu = PerCpu { user_rsp: 0 };

/// Dedicated kernel stack for syscall handling.
///
/// Shared across all processes: syscalls run with IF cleared (FMASK), so the
/// scheduler never preempts mid-syscall and only one process is ever on this
/// stack at a time.
#[repr(align(16))]
#[allow(dead_code)]
struct SyscallStack([u8; 16384]);

static mut SYSCALL_STACK: SyscallStack = SyscallStack([0; 16384]);

/// Top of [`SYSCALL_STACK`], computed in [`init`].
static mut SYSCALL_STACK_TOP: u64 = 0;

// ── MSR helpers ───────────────────────────────────────────────────────────────

unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    core::arch::asm!(
        "rdmsr",
        in("ecx") msr,
        out("eax") lo,
        out("edx") hi,
        options(nomem, nostack)
    );
    (lo as u64) | ((hi as u64) << 32)
}

unsafe fn wrmsr(msr: u32, value: u64) {
    core::arch::asm!(
        "wrmsr",
        in("ecx") msr,
        in("eax") value as u32,
        in("edx") (value >> 32) as u32,
        options(nomem, nostack)
    );
}

// ── Initialisation ────────────────────────────────────────────────────────────

/// Configure the syscall/sysret fast path.
pub fn init() {
    unsafe {
        // GS bases: kernel -> &PER_CPU, user -> 0.
        wrmsr(IA32_GS_BASE, 0);
        wrmsr(IA32_KERNEL_GS_BASE, core::ptr::addr_of!(PER_CPU) as u64);
        // The kernel is currently running on the user GS base; swap to kernel.
        core::arch::asm!("swapgs", options(nomem, nostack));

        // Enable syscall/sysret (SCE bit in EFER).
        let mut efer = rdmsr(IA32_EFER);
        efer |= 1 << 0;
        wrmsr(IA32_EFER, efer);

        // STAR: kernel CS (0x08) in [47:32]; sysret user base (0x20) in [63:48].
        // sysret computes SS = 0x20+8 = 0x28 (user data) and CS = 0x20+16 = 0x30
        // (user code), forcing RPL 3.
        wrmsr(IA32_STAR, (0x08u64 << 32) | (0x20u64 << 48));

        // LSTAR: the syscall entry point.
        wrmsr(IA32_LSTAR, syscall_entry as *const () as u64);

        // FMASK: clear IF (interrupts off during syscalls) and DF (C ABI).
        wrmsr(IA32_FMASK, 0x200 | 0x400);

        // Syscall stack top.
        SYSCALL_STACK_TOP =
            core::ptr::addr_of!(SYSCALL_STACK) as u64 + size_of::<SyscallStack>() as u64;
    }
}

// ── syscall entry / exit ──────────────────────────────────────────────────────

/// The LSTAR target. Entered from ring 3 via `syscall`, with:
/// * `rax` = syscall number, `rdi`/`rsi`/`rdx` = first three arguments,
/// * `rcx` = user return RIP, `r11` = user RFLAGS, `rsp` = user stack pointer.
#[unsafe(naked)]
extern "C" fn syscall_entry() {
    naked_asm!(
        "swapgs",           // GS base -> kernel (&PER_CPU)
        "mov gs:[0], rsp",  // save the user stack pointer
        "mov rsp, [{kstack}]",
        "push r11",         // preserve user RFLAGS (sysret return info)
        "push rcx",         // preserve user RIP (sysret return info)
        // Preserve the user's caller-saved registers: the handler is an ordinary
        // function and may clobber them, but the syscall ABI says the user gets
        // them back unchanged (only rax/rcx/r11 are modified).
        "push rdi",
        "push rsi",
        "push rdx",
        "push r8",
        "push r9",
        "push r10",
        // Rearrange into the sysv64 args: handler(num, a1, a2, a3).
        "mov rcx, rdx",
        "mov rdx, rsi",
        "mov rsi, rdi",
        "mov rdi, rax",
        "call {handler}",
        // Restore the user's registers.
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        // Restore sysret return info and go back to ring 3.
        "pop rcx",
        "pop r11",
        "mov rsp, gs:[0]",  // restore the user stack pointer
        "swapgs",           // GS base -> user
        "sysretq",
        kstack = sym SYSCALL_STACK_TOP,
        handler = sym syscall_handler,
    );
}

/// Dispatch a syscall. `num` in rdi, `a1` in rsi, `a2` in rdx, `a3` in rcx.
/// Returns the syscall result in rax.
extern "sysv64" fn syscall_handler(num: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    match num {
        SYS_WRITE => sys_write(a1, a2, a3),
        SYS_EXIT => sys_exit(a1),
        SYS_OPEN => sys_open(a1, a2),
        SYS_READ => sys_read(a1, a2, a3),
        SYS_CLOSE => sys_close(a1),
        SYS_WIN_CREATE => sys_win_create(a1),
        SYS_WIN_FILL => sys_win_fill(a1),
        _ => u64::MAX,
    }
}

/// `write(fd, buf, len)`: echo `len` bytes from the user buffer to the console.
///
/// Every pointer the user passes is treated as hostile: it is only dereferenced
/// after confirming it (and `buf + len`) lies in the canonical user half of the
/// address space. The user's page tables are active during the syscall, so the
/// bytes are directly dereferenceable.
fn sys_write(fd: u64, buf: u64, len: u64) -> u64 {
    if fd != 1 {
        return u64::MAX; // only stdout for now
    }
    if !is_user_range(buf, len) {
        return u64::MAX;
    }
    // SAFETY: `buf..buf+len` is a validated, canonical user-space range and the
    // user address space is currently loaded in CR3.
    let bytes = unsafe { core::slice::from_raw_parts(buf as *const u8, len as usize) };
    for &byte in bytes {
        crate::serial::write_byte(byte);
        crate::framebuffer::write_byte(byte);
    }
    len
}

/// `open(path, path_len)`: open a file by path, returning a file descriptor.
fn sys_open(path: u64, path_len: u64) -> u64 {
    if !is_user_range(path, path_len) {
        return u64::MAX;
    }
    // SAFETY: validated user range; the user address space is active.
    let bytes = unsafe { core::slice::from_raw_parts(path as *const u8, path_len as usize) };
    let Ok(path_str) = core::str::from_utf8(bytes) else {
        return u64::MAX;
    };
    match crate::vfs::open(path_str) {
        Some(fd) => fd as u64,
        None => u64::MAX,
    }
}

/// `read(fd, buf, len)`: read up to `len` bytes from `fd` into the user buffer.
/// Returns the number of bytes read (0 at end of file).
fn sys_read(fd: u64, buf: u64, len: u64) -> u64 {
    if !is_user_range(buf, len) {
        return u64::MAX;
    }
    // SAFETY: validated user range; the user address space is active.
    let dst = unsafe { core::slice::from_raw_parts_mut(buf as *mut u8, len as usize) };
    match crate::vfs::read(fd as usize, dst) {
        Some(n) => n as u64,
        None => u64::MAX,
    }
}

/// `close(fd)`: close a file descriptor.
fn sys_close(fd: u64) -> u64 {
    if crate::vfs::close(fd as usize) {
        0
    } else {
        u64::MAX
    }
}

// ── Display-server syscalls (Phase 8) ─────────────────────────────────────────
//
// The "tiny protocol": the user passes a pointer to a small struct, which we
// read (after validating it is in user space) and act on. This mirrors how a
// real display server would copy a request packet out of the client's memory.

/// `win_create(&{x, y, w, h})` request packet.
#[repr(C)]
struct WinCreateReq {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

/// `win_fill(&{id, x, y, w, h, color})` request packet.
#[repr(C)]
struct WinFillReq {
    id: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    color: u32,
}

// pixels used by program windows
static WINDOW_PIXELS: AtomicUsize = AtomicUsize::new(0);

/// `win_create(req)`: create a window owned by the kernel's compositor and
/// return its id (or `u64::MAX` on error).
fn sys_win_create(req: u64) -> u64 {
    if !is_user_range(req, size_of::<WinCreateReq>() as u64) {
        return u64::MAX;
    }
    // SAFETY: validated user range; `read_unaligned` avoids any alignment UB.
    let r = unsafe { core::ptr::read_unaligned(req as *const WinCreateReq) };
    let w = r.w as usize;
    let h = r.h as usize;
    // window size limit
    let (screen_w, screen_h) = crate::framebuffer::screen_size();
    if w == 0 || h == 0 || w > screen_w || h > screen_h {
        return u64::MAX;
    }
    // total window memory
    let used = WINDOW_PIXELS.load(Ordering::Relaxed);
    if used + w * h > screen_w * screen_h {
        return u64::MAX;
    }
    WINDOW_PIXELS.store(used + w * h, Ordering::Relaxed);
    crate::compositor::create_window(r.x, r.y, w, h, "user") as u64
}

/// `win_fill(req)`: fill a rectangle in a window's client buffer. Returns 0 on
/// success, `u64::MAX` on a bad id.
fn sys_win_fill(req: u64) -> u64 {
    if !is_user_range(req, size_of::<WinFillReq>() as u64) {
        return u64::MAX;
    }
    // SAFETY: validated user range; `read_unaligned` avoids any alignment UB.
    let r = unsafe { core::ptr::read_unaligned(req as *const WinFillReq) };
    let ok = crate::compositor::fill_window(
        r.id as usize,
        r.x as usize,
        r.y as usize,
        r.w as usize,
        r.h as usize,
        r.color,
    );
    if ok {
        0
    } else {
        u64::MAX
    }
}

/// `exit(code)`: retire the calling process and switch to whatever the
/// scheduler picks next (another Ready process, or back to the kernel if
/// this was the last one). Never returns to its caller.
fn sys_exit(code: u64) -> ! {
    crate::process::exit_current(code)
}

// ── Pointer validation ────────────────────────────────────────────────────────

/// The user/kernel canonical split: user addresses are `[0, 2^47)`.
const USER_SPACE_END: u64 = 0x0000_8000_0000_0000;

/// Whether `ptr..ptr+len` lies entirely within the canonical user half,
/// without wrapping.
fn is_user_range(ptr: u64, len: u64) -> bool {
    ptr < USER_SPACE_END && len <= USER_SPACE_END - ptr
}
