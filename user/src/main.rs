//! A minimal ring-3 user program.
//!
//! Compiled as a freestanding ELF and loaded by the kernel. It has no standard
//! library — it talks to the kernel directly through the `syscall` instruction.
//!
//! It opens a file from the initrd, reads it, prints its contents, closes it,
//! and exits. Syscall numbers must match `kernel/src/syscall.rs`.

#![no_std]
#![no_main]

use core::panic::PanicInfo;

const SYS_WRITE: u64 = 1;
const SYS_EXIT: u64 = 2;
const SYS_OPEN: u64 = 3;
const SYS_READ: u64 = 4;
const SYS_CLOSE: u64 = 5;

const ERR: u64 = u64::MAX;

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_exit(1);
}

/// Entry point: open files from the ramfs and the FAT disk, print their
/// contents, then spend a while doing CPU-bound work so that — when the
/// kernel runs several instances of this program as separate processes —
/// there's enough runtime for the scheduler to actually preempt it a few
/// times, rather than each instance finishing within a single timeslice.
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    read_and_print(b"/hello.txt");          // from the initrd (ramfs)
    read_and_print(b"/FAT.TXT");            // from the ATA disk (FAT16), root
    read_and_print(b"/SUBDIR/NESTED.TXT");  // from a FAT subdirectory
    read_and_print(b"/LONGFI~1.TXT");       // long-named file, matched by 8.3 alias

    for i in 0..8u32 {
        busy_spin(3_000_000);
        sys_write(1, b"work\n".as_ptr(), 5);
        let _ = i;
    }

    sys_exit(0);
}

/// A CPU-bound delay with no syscalls in it, so the only way this program's
/// progress can interleave with another instance's is real preemption.
fn busy_spin(iterations: u32) {
    let mut x: u32 = 0;
    for _ in 0..iterations {
        x = x.wrapping_add(1);
        core::hint::black_box(&mut x);
    }
}

/// Open `path`, read it, print it, and close it.
fn read_and_print(path: &[u8]) {
    let fd = sys_open(path.as_ptr(), path.len());
    if fd == ERR {
        sys_write(1, b"open failed\n".as_ptr(), 12);
        return;
    }

    let mut buf = [0u8; 256];
    let n = sys_read(fd, buf.as_mut_ptr(), buf.len());
    if n != ERR && n > 0 {
        sys_write(1, buf.as_ptr(), n as usize);
    }

    sys_close(fd);
}

// ── syscall stubs ─────────────────────────────────────────────────────────────

fn sys_write(fd: u64, buf: *const u8, len: usize) -> u64 {
    let ret: u64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") SYS_WRITE => ret,
            in("rdi") fd,
            in("rsi") buf,
            in("rdx") len,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

fn sys_open(path: *const u8, len: usize) -> u64 {
    let ret: u64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") SYS_OPEN => ret,
            in("rdi") path,
            in("rsi") len,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

fn sys_read(fd: u64, buf: *mut u8, len: usize) -> u64 {
    let ret: u64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") SYS_READ => ret,
            in("rdi") fd,
            in("rsi") buf,
            in("rdx") len,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

fn sys_close(fd: u64) -> u64 {
    let ret: u64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") SYS_CLOSE => ret,
            in("rdi") fd,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

fn sys_exit(code: u64) -> ! {
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") SYS_EXIT,
            in("rdi") code,
            options(noreturn, nostack),
        );
    }
}

