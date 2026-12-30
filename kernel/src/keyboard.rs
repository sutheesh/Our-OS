//! PS/2 keyboard driver (IRQ1) with scancode-set-1 translation and echo.
//!
//! The keyboard raises IRQ1 on the master PIC. The interrupt handler in
//! [`crate::interrupts`] reads the scancode from port 0x60 and passes it here;
//! we translate it into a character (or a control action like backspace/enter)
//! and append the result to an echo ring buffer.
//!
//! Why a buffer instead of printing directly? Once async tasks run with
//! interrupts enabled, a task may hold the framebuffer or serial spinlock when
//! a keypress arrives. If the IRQ handler tried to print, it would spin forever
//! on a lock held by the interrupted context. So the handler only *enqueues*
//! bytes; the main loop's [`service`] wakes the reader at the front of the wait
//! queue, which then drains the buffer via `pop_byte`.

use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use core::task::{Context, Poll};

use alloc::collections::VecDeque;
use spin::Mutex;

use crate::port;
use crate::task::TaskId;

// ── PS/2 ports ───────────────────────────────────────────────────────────────

const PS2_DATA: u16 = 0x60;
const PS2_STATUS: u16 = 0x64;

pub const CTRL_S: u8 = 0x13;

// extra keys
pub const KEY_UP: u8 = 0x80;
pub const KEY_DOWN: u8 = 0x81;
pub const KEY_LEFT: u8 = 0x82;
pub const KEY_RIGHT: u8 = 0x83;
pub const KEY_HOME: u8 = 0x84;
pub const KEY_END: u8 = 0x85;
pub const KEY_PAGE_UP: u8 = 0x86;
pub const KEY_PAGE_DOWN: u8 = 0x87;
pub const KEY_DELETE: u8 = 0x88;

// ── Modifier state ───────────────────────────────────────────────────────────

/// True while either Shift key is held down.
static SHIFT: AtomicBool = AtomicBool::new(false);
static CTRL: AtomicBool = AtomicBool::new(false);
/// Caps Lock toggle.
static CAPS_LOCK: AtomicBool = AtomicBool::new(false);
// arrow key prefix
static EXTENDED: AtomicBool = AtomicBool::new(false);

// ── Echo ring buffer ─────────────────────────────────────────────────────────
//
// A single-producer / single-consumer ring buffer of bytes. The producer is the
// keyboard IRQ handler (interrupt context); the consumer is the main loop. Both
// run on the same CPU, so the only concurrency is the handler preempting the
// consumer — the monotonic head/tail counters and relaxed atomics are enough to
// keep that race-free without locks.

const BUF_CAP: usize = 1024; // power of two

static BUFFER: [AtomicU8; BUF_CAP] = [const { AtomicU8::new(0) }; BUF_CAP];
static WRITE_IDX: AtomicUsize = AtomicUsize::new(0);
static READ_IDX: AtomicUsize = AtomicUsize::new(0);

// ── Async keypress delivery ──────────────────────────────────────────────────
//
// Multiple tasks can await the next keypress. Each waiter is queued FIFO by its
// task id; every keypress byte is delivered to the reader at the front of the
// queue, and only that reader is woken. This gives fair, in-order delivery when
// several readers compete for input.

static KEYBOARD_WAITERS: Mutex<VecDeque<TaskId>> = Mutex::new(VecDeque::new());

/// Flush any scancodes already queued in the keyboard's output buffer and
/// register the task-completion hook that drops stale queue entries.
pub fn init() {
    crate::task::on_task_complete(remove_waiter);
    unsafe {
        while port::inb(PS2_STATUS) & 0x01 != 0 {
            port::inb(PS2_DATA);
        }
    }
}

/// Append one byte to the echo buffer (producer: IRQ context only).
fn push_byte(byte: u8) {
    let write = WRITE_IDX.load(Ordering::Relaxed);
    let read = READ_IDX.load(Ordering::Relaxed);
    // Drop bytes when full: a flooded buffer is better than blocking the IRQ.
    if write.wrapping_sub(read) >= BUF_CAP {
        return;
    }
    BUFFER[write & (BUF_CAP - 1)].store(byte, Ordering::Relaxed);
    WRITE_IDX.store(write.wrapping_add(1), Ordering::Relaxed);
}

/// Remove one byte from the echo buffer (consumer: main loop only).
/// Returns `None` when the buffer is empty.
pub fn pop_byte() -> Option<u8> {
    let read = READ_IDX.load(Ordering::Relaxed);
    let write = WRITE_IDX.load(Ordering::Relaxed);
    if read == write {
        return None;
    }
    let byte = BUFFER[read & (BUF_CAP - 1)].load(Ordering::Relaxed);
    READ_IDX.store(read.wrapping_add(1), Ordering::Relaxed);
    Some(byte)
}

/// True when the echo buffer holds at least one byte.
#[allow(dead_code)] // used by the async keypress API below
fn has_byte() -> bool {
    READ_IDX.load(Ordering::Relaxed) != WRITE_IDX.load(Ordering::Relaxed)
}

/// Wake the reader at the front of the queue if a byte is pending.
///
/// Called from the main loop (executor context) between polling cycles. The
/// keyboard IRQ handler only *enqueues* bytes; choosing whom to wake needs the
/// wait-queue lock, so it is deferred here, where blocking is safe. This also
/// makes the wake immune to the lost-wakeup race that interrupt-context locking
/// would have.
#[allow(dead_code)] // Phase 8 drains the buffer directly for the GUI instead
pub fn service() {
    if !has_byte() {
        return;
    }
    let waiters = KEYBOARD_WAITERS.lock();
    if let Some(id) = waiters.front() {
        crate::task::wake_by_id(*id);
    }
}

/// Remove a reader's queue entry.
///
/// Registered as a task-completion hook: when a task finishes while it is still
/// waiting (e.g. it timed out), this drops its stale id so it can't sit at the
/// front of the queue and block every other reader.
fn remove_waiter(id: TaskId) {
    let mut waiters = KEYBOARD_WAITERS.lock();
    waiters.retain(|w| *w != id);
}

/// A future that resolves to the next keypress byte for the polling task.
#[allow(dead_code)] // Phase 8 routes keys to the GUI; kept for future shells
pub struct NextKey;

impl Future for NextKey {
    type Output = u8;
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<u8> {
        let id = crate::task::current_task_id();
        let mut waiters = KEYBOARD_WAITERS.lock();

        // Queue ourselves if we're not already waiting.
        if !waiters.contains(&id) {
            waiters.push_back(id);
        }

        // Deliver a byte if we're at the front and one is buffered.
        if waiters.front() == Some(&id) {
            if let Some(byte) = pop_byte() {
                waiters.pop_front();
                return Poll::Ready(byte);
            }
        }

        Poll::Pending
    }
}

/// Wait for the next keypress byte.
#[allow(dead_code)] // see [`NextKey`]
pub fn next_key() -> NextKey {
    NextKey
}

/// A future like [`NextKey`], but it gives up after `ticks` timer ticks and
/// resolves to `None` instead of blocking forever.
#[allow(dead_code)] // see [`NextKey`]
pub struct NextKeyTimeout {
    deadline: u64,
}

impl Future for NextKeyTimeout {
    type Output = Option<u8>;
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<u8>> {
        let id = crate::task::current_task_id();
        let mut waiters = KEYBOARD_WAITERS.lock();

        if !waiters.contains(&id) {
            waiters.push_back(id);
        }
        if waiters.front() == Some(&id) {
            if let Some(byte) = pop_byte() {
                waiters.pop_front();
                return Poll::Ready(Some(byte));
            }
        }
        drop(waiters);

        // Give up if the deadline has already passed. We leave our id in the
        // wait queue here — the completion hook (`remove_waiter`) drops it when
        // this task finishes.
        if crate::interrupts::ticks() >= self.deadline {
            return Poll::Ready(None);
        }

        // Otherwise register as a sleeper so the timer wakes us at the deadline
        // even if no key arrives first.
        crate::task::register_sleeper(id, self.deadline);
        Poll::Pending
    }
}

/// Wait for a keypress, or give up after `ticks` timer ticks (returning `None`).
#[allow(dead_code)] // see [`NextKey`]
pub fn next_key_timeout(ticks: u64) -> NextKeyTimeout {
    NextKeyTimeout {
        deadline: crate::interrupts::ticks() + ticks,
    }
}

/// Handle one raw scancode byte and enqueue the result for echoing.
///
/// Called from the keyboard IRQ handler. Scancode set 1: the low 7 bits are the
/// key number, and bit 7 is set on key *release*.
pub fn handle_scancode(scancode: u8) {
    if scancode == 0xE0 {
        EXTENDED.store(true, Ordering::Relaxed);
        return;
    }
    let extended = EXTENDED.swap(false, Ordering::Relaxed);
    let released = scancode & 0x80 != 0;
    let code = scancode & 0x7F;

    // Track modifiers (their release events must not echo anything).
    match code {
        0x2A | 0x36 => {
            // fake Shift
            if extended {
                return;
            }
            SHIFT.store(!released, Ordering::Relaxed);
            return;
        }
        0x1D => {
            CTRL.store(!released, Ordering::Relaxed);
            return;
        }
        0x3A => {
            if !released {
                CAPS_LOCK.store(!CAPS_LOCK.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            return;
        }
        _ => {}
    }

    // Ignore every other key release.
    if released {
        return;
    }

    // shortcuts
    if CTRL.load(Ordering::Relaxed) {
        if code == 0x1F {
            push_byte(CTRL_S);
        }
        return;
    }

    match code {
        0x01 => push_byte(0x1B), // escape
        0x0E => push_byte(0x08), // backspace
        0x1C => push_byte(b'\n'), // enter
        0x0F => {
            // Tab → four spaces.
            for _ in 0..4 {
                push_byte(b' ');
            }
        }
        0x39 => push_byte(b' '), // space
        // arrows and numpad
        0x48 => push_byte(KEY_UP),
        0x50 => push_byte(KEY_DOWN),
        0x4B => push_byte(KEY_LEFT),
        0x4D => push_byte(KEY_RIGHT),
        0x47 => push_byte(KEY_HOME),
        0x4F => push_byte(KEY_END),
        0x49 => push_byte(KEY_PAGE_UP),
        0x51 => push_byte(KEY_PAGE_DOWN),
        0x53 => push_byte(KEY_DELETE),
        _ => {
            if let Some(c) = translate(code) {
                push_byte(c as u8);
            } else {
                // Not a key we translate; nothing to deliver.
                return;
            }
        }
    }

    // A byte was enqueued; the main loop's `service` will wake a reader for it.
}

/// Map a scancode-set-1 key number to its character, honouring Shift/Caps Lock.
fn translate(code: u8) -> Option<char> {
    let shift = SHIFT.load(Ordering::Relaxed);
    let caps = CAPS_LOCK.load(Ordering::Relaxed);

    let (lower, upper) = match code {
        0x02 => ('1', '!'),
        0x03 => ('2', '@'),
        0x04 => ('3', '#'),
        0x05 => ('4', '$'),
        0x06 => ('5', '%'),
        0x07 => ('6', '^'),
        0x08 => ('7', '&'),
        0x09 => ('8', '*'),
        0x0A => ('9', '('),
        0x0B => ('0', ')'),
        0x0C => ('-', '_'),
        0x0D => ('=', '+'),
        0x10 => ('q', 'Q'),
        0x11 => ('w', 'W'),
        0x12 => ('e', 'E'),
        0x13 => ('r', 'R'),
        0x14 => ('t', 'T'),
        0x15 => ('y', 'Y'),
        0x16 => ('u', 'U'),
        0x17 => ('i', 'I'),
        0x18 => ('o', 'O'),
        0x19 => ('p', 'P'),
        0x1A => ('[', '{'),
        0x1B => (']', '}'),
        0x1E => ('a', 'A'),
        0x1F => ('s', 'S'),
        0x20 => ('d', 'D'),
        0x21 => ('f', 'F'),
        0x22 => ('g', 'G'),
        0x23 => ('h', 'H'),
        0x24 => ('j', 'J'),
        0x25 => ('k', 'K'),
        0x26 => ('l', 'L'),
        0x27 => (';', ':'),
        0x28 => ('\'', '"'),
        0x29 => ('`', '~'),
        0x2B => ('\\', '|'),
        0x2C => ('z', 'Z'),
        0x2D => ('x', 'X'),
        0x2E => ('c', 'C'),
        0x2F => ('v', 'V'),
        0x30 => ('b', 'B'),
        0x31 => ('n', 'N'),
        0x32 => ('m', 'M'),
        0x33 => (',', '<'),
        0x34 => ('.', '>'),
        0x35 => ('/', '?'),
        _ => return None,
    };

    // Letters respect Caps Lock (which inverts the Shift behaviour); symbols
    // and digits follow Shift directly.
    let is_letter = lower.is_ascii_alphabetic();
    let uppercase = if is_letter {
        caps ^ shift
    } else {
        shift
    };

    Some(if uppercase { upper } else { lower })
}
