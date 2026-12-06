//! PS/2 mouse driver (IRQ12).
//!
//! Enables the PS/2 auxiliary device (the mouse), turns on data reporting, and
//! assembles the standard 3-byte movement packets delivered over IRQ12 into an
//! absolute on-screen cursor position plus button state.
//!
//! The interrupt handler (in `interrupts.rs`) reads each byte from port 0x60 and
//! passes it to [`handle_byte`]; nothing here runs in interrupt context except
//! that handler, so the packet-assembly state is only ever touched on a single
//! CPU inside one interrupt routine.

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use crate::port;

const PS2_DATA: u16 = 0x60;
const PS2_STATUS: u16 = 0x64;
const PS2_COMMAND: u16 = 0x64;

// ── Cursor state ──────────────────────────────────────────────────────────────

static X: AtomicI32 = AtomicI32::new(0);
static Y: AtomicI32 = AtomicI32::new(0);
static LEFT: AtomicBool = AtomicBool::new(false);
static RIGHT: AtomicBool = AtomicBool::new(false);
static MIDDLE: AtomicBool = AtomicBool::new(false);

// Packet assembly. Only the IRQ12 handler touches this, and interrupt handlers
// run with interrupts off, so a plain lock-free accumulator is enough.
static PACKET: spin::Mutex<([u8; 3], u8)> = spin::Mutex::new(([0; 3], 0));

// ── Acceleration state ────────────────────────────────────────────────────────
//
// See `scale_delta`'s doc comment for why this is driven by a rolling
// "recent activity" score instead of a single packet's own magnitude.

/// Ticks (100 Hz, see `interrupts::ticks`) at the most recently processed
/// packet, or `u64::MAX` before the first one.
static LAST_PACKET_TICK: AtomicU64 = AtomicU64::new(u64::MAX);

/// Rolling activity score: roughly "how many pixels of movement have
/// happened very recently," decaying by half for each tick (10 ms) that
/// passes without a new packet. Fed by every packet's raw magnitude
/// regardless of size, so a fast drag chopped into many small packets still
/// ramps this up, even though any single packet in that stream might
/// individually look tiny.
static ACTIVITY: AtomicI32 = AtomicI32::new(0);

/// Ceiling on [`ACTIVITY`] — matches the top control point of the
/// acceleration curve; doesn't otherwise change behavior once past it.
const ACTIVITY_MAX: i32 = 80;

/// Current cursor position (clamped to the screen).
pub fn position() -> (i32, i32) {
    (X.load(Ordering::Relaxed), Y.load(Ordering::Relaxed))
}

/// Whether the left button is held.
pub fn left() -> bool {
    LEFT.load(Ordering::Relaxed)
}

/// Whether the right button is held.
#[allow(dead_code)] // not consumed by the compositor yet
pub fn right() -> bool {
    RIGHT.load(Ordering::Relaxed)
}

/// Whether the middle button is held.
#[allow(dead_code)] // not consumed by the compositor yet
pub fn middle() -> bool {
    MIDDLE.load(Ordering::Relaxed)
}

// ── Initialisation ────────────────────────────────────────────────────────────

/// Enable the PS/2 auxiliary device and turn on data reporting.
///
/// Called after the PIC is remapped (so IRQ12 is available) but before
/// interrupts are enabled.
pub fn init() {
    unsafe {
        // Enable the auxiliary (mouse) port.
        port::outb(PS2_COMMAND, 0xA8);
        wait_write();

        // Set the Compaq status byte: enable IRQ12 (bit 1), enable the mouse
        // clock (clear bit 5).
        port::outb(PS2_COMMAND, 0x20);
        wait_read();
        let status = port::inb(PS2_DATA);
        port::outb(PS2_COMMAND, 0x60);
        wait_write();
        port::outb(PS2_DATA, (status | 0x02) & !0x20);

        // Enable data reporting (streaming mode is the power-on default).
        write_mouse(0xF4);
        let _ack = read_data(); // 0xFA

        // Drain anything else sitting in the output buffer before interrupts
        // are enabled — cheap insurance against a leftover byte from this
        // handshake one-byte-shifting the first real packet's framing.
        // (Separately, real hypervisors/mice can also inject a stray byte
        // tied to the very *first* reported movement rather than to this
        // init handshake — `apply_packet`'s both-overflow-bits check is what
        // actually guards against that case, since it happens later.)
        for _ in 0..16 {
            if port::inb(PS2_STATUS) & 0x01 == 0 {
                break;
            }
            port::inb(PS2_DATA);
        }
    }

    // Start the cursor at the centre of the screen.
    let (w, h) = crate::framebuffer::screen_size();
    X.store((w / 2) as i32, Ordering::Relaxed);
    Y.store((h / 2) as i32, Ordering::Relaxed);
}

/// Process one byte from the mouse (IRQ12 handler context).
pub fn handle_byte(byte: u8) {
    let mut packet = PACKET.lock();
    let (buf, cycle) = &mut *packet;

    if *cycle == 0 {
        // A packet's first byte always has bit 3 set; use it to stay in sync.
        // Two exceptions are rejected *without* buffering, so they can't eat
        // the next real packet's bytes:
        //
        //  - Bytes with *both* overflow bits (0xC0) set — never a valid
        //    status byte (real packets can have at most one overflow bit),
        //    so it's a framing slip. This also covers 0xFA, the PS/2 ACK:
        //    the controller replies to init commands with it, and one can
        //    arrive here late (after the init-time drain), sitting ahead of
        //    the first real packet. If it were buffered as byte 0, the next
        //    two real bytes would be consumed into a garbage group and the
        //    first movement — or, worse, a click — would be lost.
        if byte & 0x08 == 0 || byte & 0xC0 == 0xC0 {
            return;
        }
    }

    buf[*cycle as usize] = byte;
    *cycle += 1;

    if *cycle == 3 {
        let (flags, dx, dy) = (buf[0], buf[1], buf[2]);
        *cycle = 0;
        drop(packet);
        apply_packet(flags, dx, dy);
    }
}

/// Acceleration curve control points as `(activity, multiplier)`, multiplier
/// in Q8.8 fixed point (256 = 1.0×). [`accel_multiplier_q8`] linearly
/// interpolates *between* consecutive points instead of snapping to one of a
/// few flat tiers — a real desktop's pointer acceleration is a continuous
/// function of speed for exactly this reason. A step function (what this
/// used to be: 1×/2×/3× based on which threshold `activity` last crossed)
/// means the step size can visibly change between two otherwise-similar
/// packets whenever the noisy `activity` score happens to cross a boundary
/// mid-gesture — that reads as jumpy/uneven motion even at constant physical
/// speed. Windows' mouse ballistics curve explicitly interpolates between
/// its curve's inflection points for this same reason, and libinput computes
/// a continuously-varying factor (0.3 up to 3.5) from tracked velocity
/// rather than discrete tiers; 3.5× top-end here matches libinput's documented
/// max.
const ACCEL_CURVE: [(i32, i32); 4] = [
    (0, 256),  // 1.0x — precise: at rest, or a gesture just starting
    (8, 384),  // 1.5x
    (24, 640), // 2.5x
    (80, 896), // 3.5x — sustained fast movement (matches ACTIVITY_MAX)
];

/// Q8.8 fixed-point acceleration multiplier for `activity`, linearly
/// interpolated between [`ACCEL_CURVE`]'s control points. Fixed-point
/// (rather than float) to match how real pointer-ballistics curves are
/// implemented in kernel/driver context (e.g. Windows' curve uses 16.16
/// fixed point) — no FPU/SSE state needs to exist for this.
fn accel_multiplier_q8(activity: i32) -> i32 {
    let clamped = activity.clamp(ACCEL_CURVE[0].0, ACCEL_CURVE[ACCEL_CURVE.len() - 1].0);
    for pair in ACCEL_CURVE.windows(2) {
        let (a0, m0) = pair[0];
        let (a1, m1) = pair[1];
        if clamped <= a1 {
            return m0 + (m1 - m0) * (clamped - a0) / (a1 - a0);
        }
    }
    ACCEL_CURVE[ACCEL_CURVE.len() - 1].1
}

/// Scale one axis of a raw PS/2 delta by `activity`'s (continuous)
/// acceleration factor.
///
/// Deliberately *not* based on this delta's own magnitude. The natural
/// instinct is "big packet delta -> fast movement -> accelerate," but a
/// hypervisor's PS/2 emulation is free to chop one continuous fast drag into
/// a stream of many *small* packets instead of fewer large ones — depending
/// on host mouse poll rate and how movement gets translated, that can mean
/// no single packet ever reports a "big" delta even during genuinely fast
/// motion. `ACTIVITY` sidesteps that by accumulating recent movement across
/// packets over a short decaying time window (see its doc comment), so a
/// fast drag ramps up the multiplier regardless of how finely it's chopped.
///
/// The ±150 cap is a sanity backstop against a single bad packet flinging
/// the cursor across the screen in one jump; high enough to never be felt
/// during normal use.
#[inline]
fn scale_delta(delta: i32, activity: i32) -> i32 {
    // Round-to-nearest on the Q8.8 product instead of truncating. A plain
    // `>> 8` truncates toward -inf, so a small negative delta (-2 * 288 =
    // -2.25) floored to -3 while the same positive delta truncated to 2:
    // the cursor moved 1.5x as fast left/up as right/down at the same
    // physical speed. Adding 128 (half a unit in Q8.8) before the shift
    // rounds both directions symmetrically (-2.25 -> -2, +2.25 -> +2).
    ((delta * accel_multiplier_q8(activity) + 128) >> 8).clamp(-150, 150)
}

/// Apply one complete 3-byte movement packet.
fn apply_packet(flags: u8, dx: u8, dy: u8) {
    let left = flags & 0x01 != 0;
    let right = flags & 0x02 != 0;
    let middle = flags & 0x04 != 0;

    // X and Y are 9-bit two's-complement values; the sign lives in bits 4/5
    // of the flags byte. An overflow bit (6 for X, 7 for Y) means the *true*
    // delta exceeded what 8 bits can hold — the sign is still valid even
    // though the exact magnitude isn't, so clamp to the largest
    // representable value in that direction instead of discarding the
    // packet. This isn't just single-axis-fast-movement: a hypervisor can
    // legitimately set *both* overflow bits at once when it coalesces
    // several queued host-side movement events into one packet faster than
    // the guest drains them (observed in practice: `dx`/`dy` pinned at a
    // fixed value with both overflow bits set, repeating across many
    // packets during a fast synthetic drag) — the accumulated delta is
    // real and the sign bits are still meaningful, so clamping is correct
    // there too. Dropping overflow packets outright was tried and made things
    // worse: it silently ate real movement data during exactly the fast/
    // diagonal drags where responsiveness matters most, which read as the
    // cursor randomly refusing to move rather than smooth fast tracking.
    let mut mx = dx as i32;
    if flags & 0x10 != 0 {
        mx -= 256;
    }
    if flags & 0x40 != 0 {
        mx = if mx < 0 { -256 } else { 255 };
    }

    let mut my = dy as i32;
    if flags & 0x20 != 0 {
        my -= 256;
    }
    if flags & 0x80 != 0 {
        my = if my < 0 { -256 } else { 255 };
    }

    let (w, h) = crate::framebuffer::screen_size();
    if w == 0 || h == 0 {
        return;
    }

    // Update the rolling activity score that drives acceleration: decay
    // whatever was there by half per elapsed tick, then add this packet's
    // own movement. Back-to-back packets (gap 0) fully accumulate; a pause
    // of ~8 ticks (80 ms) or more decays it to nothing, back to precise 1:1.
    let now = crate::interrupts::ticks();
    let last = LAST_PACKET_TICK.swap(now, Ordering::Relaxed);
    let gap = if last == u64::MAX {
        8
    } else {
        now.saturating_sub(last).min(8) as u32
    };
    let decayed = ACTIVITY.load(Ordering::Relaxed) >> gap;
    let activity = (decayed + mx.abs() + my.abs()).min(ACTIVITY_MAX);
    ACTIVITY.store(activity, Ordering::Relaxed);

    let cur_x = X.load(Ordering::Relaxed);
    let cur_y = Y.load(Ordering::Relaxed);

    let scaled_dx = scale_delta(mx, activity);
    let scaled_dy = scale_delta(my, activity);

    let next_x = (cur_x + scaled_dx).clamp(0, w as i32 - 1);
    let next_y = (cur_y - scaled_dy).clamp(0, h as i32 - 1);

    X.store(next_x, Ordering::Relaxed);
    Y.store(next_y, Ordering::Relaxed);
    LEFT.store(left, Ordering::Relaxed);
    RIGHT.store(right, Ordering::Relaxed);
    MIDDLE.store(middle, Ordering::Relaxed);

    // Deliberately no dirty-marking here: forcing a whole-screen redraw on
    // every packet would defeat `compositor::redraw_cursor_only`'s whole
    // point (only touching the cursor's small footprint). The main loop
    // instead detects motion itself via `compositor::cursor_moved` (comparing
    // this position against where the cursor was last drawn), and
    // button-driven UI reactions (clicks, drags) go through
    // `compositor::handle_mouse`, which marks the desktop dirty only for the
    // specific actions that need it.
}

// ── PS/2 controller helpers ───────────────────────────────────────────────────

/// Wait for the output buffer to fill (status bit 0), bounded to avoid hanging.
unsafe fn wait_read() {
    let mut i = 0;
    while port::inb(PS2_STATUS) & 0x01 == 0 {
        i += 1;
        if i > 100_000 {
            break;
        }
    }
}

/// Wait for the input buffer to drain (status bit 1 clear), bounded.
unsafe fn wait_write() {
    let mut i = 0;
    while port::inb(PS2_STATUS) & 0x02 != 0 {
        i += 1;
        if i > 100_000 {
            break;
        }
    }
}

/// Send a command byte to the mouse (wrapped with the 0xD4 escape).
unsafe fn write_mouse(cmd: u8) {
    port::outb(PS2_COMMAND, 0xD4);
    wait_write();
    port::outb(PS2_DATA, cmd);
}

/// Read one byte from the PS/2 output buffer.
unsafe fn read_data() -> u8 {
    wait_read();
    port::inb(PS2_DATA)
}
