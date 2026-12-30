//! Preemptive round-robin scheduler for ring-3 processes.
//!
//! Each [`Process`] gets its own address space (a private PML4, via
//! [`crate::user::load_elf`]) and its own private kernel stack. A process's
//! saved context is nothing but a pointer into that stack: fifteen general
//! registers followed by the CPU's own interrupt frame (RIP, CS, RFLAGS, RSP,
//! SS), laid out exactly as [`timer_isr`] leaves it mid-preemption. Launching
//! a process for the first time and resuming a preempted one are therefore
//! the same machine operation — the only difference is whether that stack
//! image was fabricated by [`Process::spawn`] or saved by a real interrupt.
//!
//! # Where scheduling happens
//!
//! All of it runs inside interrupt or syscall context, never in ordinary
//! kernel code:
//!
//! * [`timer_isr`] preempts whichever process the PIT interrupted and jumps
//!   directly into the next Ready one (or the same one, if it's alone).
//! * [`exit_current`] (the `exit` syscall) retires the current process and
//!   jumps to the next Ready one the same way.
//!
//! Kernel (ring-0) code itself is never preempted by this scheduler — it only
//! runs between [`run`]'s call and the first process launch, and after the
//! last process exits. [`run`] disables interrupts for that narrow setup
//! window (mirroring the discipline interrupt gates already give us during
//! [`timer_isr`] and the `syscall` entry path) so a stray tick can never
//! catch the kernel mid-handoff and mistake it for a process.
//!
//! # Concurrency
//!
//! Single CPU, no SMP: [`SCHEDULER`] is a bare `static mut` guarded by
//! disabling interrupts around any access from ordinary (non-ISR, non-syscall)
//! kernel code, the same convention `paging.rs` and the GDT/IDT statics use
//! elsewhere in this kernel.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::arch::naked_asm;

use crate::gdt::{self, USER_CODE_RPL3, USER_DATA_RPL3};
use crate::serial_println;

/// Private kernel stack given to each process (holds its saved context when
/// it isn't running, plus room for nested interrupts while it is).
const KERNEL_STACK_SIZE: usize = 16 * 1024;

// crashed program
pub const CRASH_EXIT_CODE: u64 = 139;

/// Number of general-purpose registers saved/restored around a switch.
const GPR_COUNT: usize = 15;
/// GPR region + the CPU's own interrupt frame (RIP, CS, RFLAGS, RSP, SS).
const FRAME_WORDS: usize = GPR_COUNT + 5;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ready,
    Zombie,
}

struct Process {
    pid: u32,
    cr3: usize,
    /// Owns the stack storage; never read directly, only through raw
    /// pointers derived from `kstack_top`/`saved_rsp`.
    #[allow(dead_code)]
    kstack: Box<[u8]>,
    /// Fixed top-of-stack address, loaded into TSS.RSP0 while this process
    /// runs so the *next* trap from ring 3 lands on its own private stack.
    kstack_top: u64,
    /// Saved kernel-stack pointer; meaningful only while not running.
    saved_rsp: u64,
    state: State,
    exit_code: u64,
}

impl Process {
    /// Load `elf` into a fresh address space and fabricate an initial saved
    /// context that lands at its entry point in ring 3 the first time it's
    /// switched to — indistinguishable, from the scheduler's point of view,
    /// from a process that has already run and been preempted.
    fn spawn(elf: &[u8], pid: u32) -> Result<Process, &'static str> {
        let prog = crate::user::load_elf(elf)?;

        let mut kstack: Box<[u8]> = alloc::vec![0u8; KERNEL_STACK_SIZE].into_boxed_slice();
        let kstack_top = (kstack.as_mut_ptr() as u64 + KERNEL_STACK_SIZE as u64) & !0xF;

        // Low address -> high address: 15 zeroed GPRs (r15..rax, matching the
        // push order in `timer_isr`), then the interrupt frame iretq expects.
        let frame: [u64; FRAME_WORDS] = [
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // r15, r14, ..., rax
            prog.entry,           // RIP
            USER_CODE_RPL3 as u64, // CS
            0x202,                 // RFLAGS (IF set)
            prog.stack_top,        // RSP
            USER_DATA_RPL3 as u64, // SS
        ];
        let saved_rsp = kstack_top - (FRAME_WORDS * 8) as u64;
        // SAFETY: `saved_rsp` is inside the stack allocation we just made,
        // 8-byte aligned (kstack_top is 16-byte aligned, FRAME_WORDS is odd
        // but the *8 keeps 8-byte alignment, which is all a u64 write needs).
        unsafe {
            core::ptr::copy_nonoverlapping(frame.as_ptr(), saved_rsp as *mut u64, FRAME_WORDS);
        }

        Ok(Process {
            pid,
            cr3: prog.cr3,
            kstack,
            kstack_top,
            saved_rsp,
            state: State::Ready,
            exit_code: 0,
        })
    }
}

struct Scheduler {
    processes: Vec<Process>,
    current: usize,
    /// Whether the scheduler is between the first process launch and the
    /// last process exit — i.e. whether a timer tick should switch at all.
    active: bool,
}

impl Scheduler {
    const fn new() -> Scheduler {
        Scheduler {
            processes: Vec::new(),
            current: 0,
            active: false,
        }
    }

    /// The next Ready process after `from`, wrapping around and including
    /// `from` itself (so a lone survivor resumes itself). `None` if nothing
    /// is Ready.
    fn next_ready(&self, from: usize) -> Option<usize> {
        let n = self.processes.len();
        if n == 0 {
            return None;
        }
        (1..=n)
            .map(|i| (from + i) % n)
            .find(|&idx| self.processes[idx].state == State::Ready)
    }
}

static mut SCHEDULER: Scheduler = Scheduler::new();

/// Kernel context captured by [`run`] just before launching the first
/// process; restored by [`return_to_kernel`] once the last one exits.
static mut KERNEL_RSP_SAVE: u64 = 0;
static mut KERNEL_CR3_SAVE: u64 = 0;

fn sched() -> &'static mut Scheduler {
    // SAFETY: single CPU; every access either happens with interrupts
    // disabled (the `run` setup window) or from ISR/syscall context, which
    // interrupt gates and FMASK already keep non-reentrant.
    unsafe { &mut *core::ptr::addr_of_mut!(SCHEDULER) }
}

// ── Launching a batch of processes ────────────────────────────────────────────

/// Load and run `elf_images` as concurrent, preemptively-scheduled ring-3
/// processes. Blocks (from the caller's perspective — the kernel is not
/// actually spinning, just suspended) until every one of them has exited,
/// then returns their exit codes in launch order.
pub fn run(elf_images: &[&[u8]]) -> Vec<u64> {
    // SAFETY: `cli` for the whole setup window below, so a stray tick can
    // never observe `active == true` before a real process is running.
    unsafe { core::arch::asm!("cli", options(nomem, nostack)) };

    let s = sched();
    s.processes.clear();
    for (i, elf) in elf_images.iter().enumerate() {
        match Process::spawn(elf, i as u32) {
            Ok(p) => {
                serial_println!("[sched] pid {} loaded", i);
                s.processes.push(p);
            }
            Err(e) => serial_println!("[sched] pid {} failed to load: {}", i, e),
        }
    }

    if s.processes.is_empty() {
        unsafe { core::arch::asm!("sti", options(nomem, nostack)) };
        return Vec::new();
    }

    s.current = 0;
    s.active = true;
    let first_rsp = s.processes[0].saved_rsp;
    let first_cr3 = s.processes[0].cr3 as u64;
    gdt::set_rsp0(s.processes[0].kstack_top);

    // Save the kernel's context and jump into process 0. Control returns
    // here — via `return_to_kernel`'s `ret`, not a normal function return —
    // only after the last process calls `exit`.
    kickoff(first_rsp, first_cr3);

    let s = sched();
    s.processes.iter().map(|p| p.exit_code).collect()
}

/// Save the kernel's RSP/CR3, then jump into the first process exactly as
/// [`switch_to`] does. Declared without `-> !`: it genuinely does return to
/// its caller (`run`), just via [`return_to_kernel`]'s `ret` rather than a
/// normal `ret` here — the two share the stack frame this function saves.
#[unsafe(naked)]
extern "C" fn kickoff(target_rsp: u64, target_cr3: u64) {
    // sysv64: rdi = target_rsp, rsi = target_cr3.
    //
    // `run` calls us as a normal `extern "C"` function, so it expects every
    // callee-saved register (rbx, rbp, r12–r15) to survive the call — those
    // are the registers it keeps live values in across `kickoff`, most
    // importantly r13, which holds the return-slot pointer for `run`'s
    // `Vec<u64>` result. But control only ever comes back via
    // [`return_to_kernel`]'s bare `ret`, which by itself restores nothing.
    // So we park those registers on the kernel stack here (right below
    // `run`'s return address) and let [`return_to_kernel`] pop them back
    // before `ret` — making the whole handoff indistinguishable from a
    // normal call return from `run`'s point of view.
    naked_asm!(
        "push rbp", "push rbx", "push r12", "push r13", "push r14", "push r15",
        "mov [{k_rsp}], rsp",
        "mov rax, cr3",
        "mov [{k_cr3}], rax",
        "mov cr3, rsi",
        "mov rsp, rdi",
        "pop r15", "pop r14", "pop r13", "pop r12",
        "pop r11", "pop r10", "pop r9", "pop r8",
        "pop rbp", "pop rdi", "pop rsi", "pop rdx",
        "pop rcx", "pop rbx", "pop rax",
        "swapgs", // GS base: kernel (&PER_CPU) -> user (0), as `enter_user` used to do
        "iretq",
        k_rsp = sym KERNEL_RSP_SAVE,
        k_cr3 = sym KERNEL_CR3_SAVE,
    );
}

/// Restore the kernel's RSP/CR3 and the callee-saved registers [`kickoff`]
/// parked on the stack, then return to whoever called [`kickoff`]. Used
/// once, when the last process exits.
#[unsafe(naked)]
extern "C" fn return_to_kernel() -> ! {
    naked_asm!(
        "mov rax, [{k_cr3}]",
        "mov cr3, rax",
        "mov rsp, [{k_rsp}]",
        "pop r15", "pop r14", "pop r13", "pop r12",
        "pop rbx", "pop rbp",
        "sti", // FMASK/the interrupt gate left IF cleared; the kernel wants it back
        "ret",
        k_cr3 = sym KERNEL_CR3_SAVE,
        k_rsp = sym KERNEL_RSP_SAVE,
    );
}

/// Switch directly to a different process's saved context. Never returns.
#[unsafe(naked)]
extern "C" fn switch_to(target_rsp: u64, target_cr3: u64) -> ! {
    // sysv64: rdi = target_rsp, rsi = target_cr3.
    naked_asm!(
        "mov cr3, rsi",
        "mov rsp, rdi",
        "pop r15", "pop r14", "pop r13", "pop r12",
        "pop r11", "pop r10", "pop r9", "pop r8",
        "pop rbp", "pop rdi", "pop rsi", "pop rdx",
        "pop rcx", "pop rbx", "pop rax",
        "swapgs", // called from the syscall path (GS = kernel); flip back to user
        "iretq",
    );
}

// ── Retiring the current process ──────────────────────────────────────────────

/// `exit(code)`: retire the running process and switch away. Called from the
/// syscall handler, so interrupts are already off (FMASK cleared IF on
/// entry) — no race with a concurrent timer tick.
pub fn exit_current(code: u64) -> ! {
    let s = sched();
    let cur = s.current;
    s.processes[cur].state = State::Zombie;
    s.processes[cur].exit_code = code;
    let pid = s.processes[cur].pid;
    serial_println!("[sched] pid {} exited with code {}", pid, code);

    match s.next_ready(cur) {
        Some(next) => {
            s.current = next;
            let rsp = s.processes[next].saved_rsp;
            let cr3 = s.processes[next].cr3 as u64;
            gdt::set_rsp0(s.processes[next].kstack_top);
            switch_to(rsp, cr3)
        }
        None => {
            s.active = false;
            return_to_kernel()
        }
    }
}

// ── Timer-driven preemption ───────────────────────────────────────────────────

/// The IDT's vector-0x20 handler, installed in place of an
/// `extern "x86-interrupt"` function. Fully naked: it saves every GPR itself,
/// hands the saved stack pointer to [`timer_tick`], and either resumes the
/// same context or lands on a different process's, depending on what that
/// call returns — the CPU's own `iretq` doesn't care which.
///
/// No `swapgs` here (unlike [`kickoff`]/[`switch_to`]): whenever this fires
/// mid-process, GS base is already the user value (0) on entry and stays
/// untouched throughout, which is exactly what ring 3 expects on the way
/// back out — whether it's the same process or a different one.
#[unsafe(naked)]
pub extern "C" fn timer_isr() {
    naked_asm!(
        "push rax", "push rbx", "push rcx", "push rdx",
        "push rsi", "push rdi", "push rbp",
        "push r8", "push r9", "push r10", "push r11",
        "push r12", "push r13", "push r14", "push r15",
        "mov rdi, rsp", // sysv64 arg0 = pointer to the saved frame
        "call {tick}",
        "mov rsp, rax", // may be unchanged, or a different process's stack
        "pop r15", "pop r14", "pop r13", "pop r12", "pop r11",
        "pop r10", "pop r9", "pop r8",
        "pop rbp", "pop rdi", "pop rsi", "pop rdx", "pop rcx", "pop rbx", "pop rax",
        "iretq",
        tick = sym timer_tick,
    );
}

/// PIT tick bookkeeping plus (when a process is running) round-robin
/// preemption. Returns the stack pointer `timer_isr` should resume on: the
/// same one it was called with if nothing changed, or a different process's.
extern "sysv64" fn timer_tick(saved_rsp: u64) -> u64 {
    crate::interrupts::tick();
    crate::interrupts::send_eoi();

    let s = sched();
    if !s.active {
        // No process is running (kernel code, or the narrow `run` setup
        // window, which is `cli`-protected anyway) — plain tick, no switch.
        return saved_rsp;
    }

    let cur = s.current;
    s.processes[cur].saved_rsp = saved_rsp;

    let next = s.next_ready(cur).unwrap_or(cur);
    if next != cur {
        s.current = next;
        gdt::set_rsp0(s.processes[next].kstack_top);
        let cr3 = s.processes[next].cr3;
        // SAFETY: `cr3` is a valid PML4 physical address built by
        // `paging::new_user_pml4` and populated by the ELF loader.
        unsafe { core::arch::asm!("mov cr3, {}", in(reg) cr3, options(nostack)) };
    }
    s.processes[next].saved_rsp
}
