//! Async/await task executor (single CPU, cooperative).
//!
//! Tasks are boxed, pinned futures. A `spin`-locked list of pending tasks and a
//! ready queue drive polling. A future yields control by returning
//! [`core::task::Poll::Pending`]; when it becomes ready, the relevant event
//! source re-queues it. Sleepers register themselves (by task id and deadline)
//! in [`SLEEPERS`] and are woken by the PIT handler via [`wake_due_sleepers`];
//! the keyboard driver keeps its own wait queue and wakes readers from the main
//! loop. This way only tasks whose event has actually fired are re-polled.
//!
//! We run on one CPU. The interrupt-safe paths ([`wake_by_id`],
//! [`wake_due_sleepers`]) use `try_lock` so they can never deadlock if they
//! preempt the executor.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use spin::Mutex;

/// A unique identifier for a spawned task.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct TaskId(u64);

/// The next task id to hand out.
#[allow(dead_code)] // unused until a background task is spawned
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The id of the task currently being polled (set by the executor around each
/// `poll_task` call; 0 means "no task"). Futures that need to know which task
/// they belong to — e.g. the keyboard future, which queues readers by id so
/// several awaiters are served fairly — read it via [`current_task_id`].
static CURRENT_ID: AtomicU64 = AtomicU64::new(0);

struct Task {
    id: TaskId,
    future: Pin<Box<dyn Future<Output = ()> + Send>>,
}

/// Ready-to-poll task ids. Wake sources push ids here via [`wake_by_id`].
static READY_QUEUE: Mutex<VecDeque<TaskId>> = Mutex::new(VecDeque::new());

/// All live (not yet completed) tasks.
static TASKS: Mutex<Vec<Task>> = Mutex::new(Vec::new());

/// Callbacks invoked with a task's id when that task completes. Subsystems that
/// key their state on task ids (e.g. the keyboard's reader wait queue) register
/// here so they can drop stale entries when a task finishes.
static COMPLETION_HOOKS: Mutex<Vec<fn(TaskId)>> = Mutex::new(Vec::new());

/// Spawn a task and return its id. The task runs the next time the executor is
/// driven by [`run_ready_tasks`].
#[allow(dead_code)] // async API kept for future background tasks/shells
pub fn spawn(future: impl Future<Output = ()> + Send + 'static) -> TaskId {
    let id = TaskId(NEXT_ID.fetch_add(1, Ordering::Relaxed));
    TASKS.lock().push(Task {
        id,
        future: Box::pin(future),
    });
    READY_QUEUE.lock().push_back(id);
    id
}

/// Wake a specific task by id.
///
/// Used both by the [`RawWaker`] and by wake sources (e.g. the keyboard driver
/// waking the reader at the front of its queue). `try_lock` keeps it safe in
/// interrupt context: if the executor holds the ready queue at that instant,
/// the wake is dropped, so the caller must be prepared to retry on a later
/// event (the timer re-checks sleepers every tick).
pub fn wake_by_id(id: TaskId) {
    if let Some(mut queue) = READY_QUEUE.try_lock() {
        queue.push_back(id);
    }
}

/// The id of the task currently being polled, or `TaskId(0)` if none.
#[allow(dead_code)]
pub fn current_task_id() -> TaskId {
    TaskId(CURRENT_ID.load(Ordering::Relaxed))
}

/// Register a callback invoked with a task's id when that task completes.
///
/// Used to clean up wait-queue entries (and any other per-task state) a
/// subsystem keeps keyed by task id. Register once during initialisation.
pub fn on_task_complete(callback: fn(TaskId)) {
    COMPLETION_HOOKS.lock().push(callback);
}

/// Sleeping tasks, stored as `(task id, wake deadline in ticks)`.
static SLEEPERS: Mutex<Vec<(TaskId, u64)>> = Mutex::new(Vec::new());

/// Register a task as sleeping until `deadline` (called by the `Sleep` future).
///
/// A task awaits at most one sleep at a time, so any existing entry for the id
/// is replaced rather than appended.
#[allow(dead_code)]
pub fn register_sleeper(id: TaskId, deadline: u64) {
    let mut sleepers = SLEEPERS.lock();
    if let Some(slot) = sleepers.iter_mut().find(|(tid, _)| *tid == id) {
        slot.1 = deadline;
    } else {
        sleepers.push((id, deadline));
    }
}

/// Forget a task's sleeper entry (called when the task completes).
fn remove_sleeper(id: TaskId) {
    let mut sleepers = SLEEPERS.lock();
    sleepers.retain(|(tid, _)| *tid != id);
}

/// Wake every sleeper whose deadline has passed.
///
/// Called from the PIT interrupt handler each tick. `try_lock` keeps it safe in
/// interrupt context: if the executor is mid-registration at that instant, we
/// skip this tick and retry on the next one, so a wake is never lost for long.
pub fn wake_due_sleepers() {
    let now = crate::interrupts::ticks();
    if let Some(mut sleepers) = SLEEPERS.try_lock() {
        let mut i = 0;
        while i < sleepers.len() {
            if sleepers[i].1 <= now {
                let (id, _) = sleepers.swap_remove(i);
                wake_by_id(id);
                // Re-check the element swapped into position `i`.
            } else {
                i += 1;
            }
        }
    }
}

/// Poll ready tasks until the queue empties. Returns when there is nothing left
/// to do, so callers can `hlt` until the next interrupt.
pub fn run_ready_tasks() {
    loop {
        let next = READY_QUEUE.lock().pop_front();
        let Some(id) = next else {
            break;
        };
        poll_task(id);
    }
}

/// Poll one task by id; drop it when it completes, re-queue if it's still pending.
fn poll_task(id: TaskId) {
    // Remove the task from the live set so we can poll it without holding locks.
    let mut task = {
        let mut tasks = TASKS.lock();
        let index = tasks.iter().position(|t| t.id == id);
        match index {
            Some(i) => tasks.swap_remove(i),
            None => return, // already completed / not found
        }
    };

    let waker = task_waker(id);
    let mut cx = Context::from_waker(&waker);

    // Record which task is being polled, so futures can look up their own id.
    CURRENT_ID.store(id.0, Ordering::Relaxed);
    let result = task.future.as_mut().poll(&mut cx);
    CURRENT_ID.store(0, Ordering::Relaxed);

    match result {
        Poll::Ready(()) => {
            // Drop the completed future, then forget any per-task state (its
            // sleeper entry, plus any wait-queue entries via the hooks).
            drop(task);
            remove_sleeper(id);
            for hook in COMPLETION_HOOKS.lock().iter() {
                hook(id);
            }
        }
        Poll::Pending => {
            // Still waiting; put it back and let the waker re-queue it later.
            TASKS.lock().push(task);
        }
    }
}

// ── Waker plumbing ────────────────────────────────────────────────────────────
//
// The `RawWaker` stores the `TaskId` directly in the data pointer (no allocation
// needed), and `wake`/`wake_by_ref` push the id back onto the ready queue.

fn task_waker(id: TaskId) -> Waker {
    unsafe { Waker::from_raw(raw_waker(id)) }
}

fn raw_waker(id: TaskId) -> RawWaker {
    fn clone_raw(ptr: *const ()) -> RawWaker {
        raw_waker(TaskId(ptr as usize as u64))
    }
    fn wake_raw(ptr: *const ()) {
        wake_by_id(TaskId(ptr as usize as u64));
    }
    fn wake_by_ref_raw(ptr: *const ()) {
        wake_by_id(TaskId(ptr as usize as u64));
    }
    fn drop_raw(_ptr: *const ()) {}

    static VTABLE: RawWakerVTable =
        RawWakerVTable::new(clone_raw, wake_raw, wake_by_ref_raw, drop_raw);
    RawWaker::new(id.0 as *const (), &VTABLE)
}

// ── Futures ───────────────────────────────────────────────────────────────────

/// A future that resolves once the PIT tick counter reaches a deadline.
#[allow(dead_code)]
pub struct Sleep {
    deadline: u64,
}

impl Sleep {
    /// Sleep for `ticks` timer ticks (100 Hz → `ticks / 100` seconds).
    #[allow(dead_code)]
    pub fn new(ticks: u64) -> Self {
        Sleep {
            deadline: crate::interrupts::ticks() + ticks,
        }
    }
}

impl Future for Sleep {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if crate::interrupts::ticks() >= self.deadline {
            Poll::Ready(())
        } else {
            // Register our deadline; the PIT handler wakes us once it passes.
            register_sleeper(current_task_id(), self.deadline);
            Poll::Pending
        }
    }
}

/// Sleep for `ticks` timer ticks. Convenience wrapper for [`Sleep::new`].
#[allow(dead_code)]
pub fn sleep(ticks: u64) -> Sleep {
    Sleep::new(ticks)
}
