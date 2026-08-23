//! The run queue, and deciding who runs next.
//!
//! Round robin over runnable tasks, with an idle task at the back for when
//! there is nothing else. Every switch goes through [`schedule`], whether it
//! was asked for ([`yield_now`]) or imposed ([`preempt`]).
//!
//! # The lock is dropped before the switch
//!
//! [`schedule`] takes the run queue, chooses a successor, and switches. Holding
//! the guard across that switch would be wrong twice over: the lock would be
//! held while a *different* task ran, so the next task to call `schedule` would
//! spin on it with `IF` clear and never stop; and two tasks would have a live
//! `&mut` to the same queue, which is the same objection `console` already
//! makes about two live `&mut Console`.
//!
//! So the guard is dropped first, and what keeps the window between dropping it
//! and switching safe is that `IF` is clear -- not that the lock is held. On
//! one CPU those are the same statement, and the difference between them is the
//! whole of SMP.
//!
//! `IF` is cleared *before* the lock is taken, which makes the guard's own
//! `reenable` false so its drop leaves the flag alone. What restores it is a
//! local variable, and it has to be: it is a fact about one thread of control
//! and there are several now. It lives on the switching task's own stack,
//! travels with it, and is read again whenever that task is resumed -- possibly
//! much later, inside somebody else's call to this function.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::arch::x86_64::cpu;
use crate::backtrace;
use crate::sync::IrqSpinLock;
use crate::task::{SpawnError, State, Task, TaskId, switch};

struct Scheduler {
    tasks: Vec<Box<Task>>,
    /// Index into `tasks` of the one that is running.
    current: usize,
    /// Switches performed, for the boot report.
    switches: u64,
}

/// Boxed, so that a `Vec` reallocation on the next `spawn` does not move a
/// `Task` out from under the `*mut u64` a live `switch_to` is holding into it.
static SCHEDULER: IrqSpinLock<Option<Scheduler>> = IrqSpinLock::new(None);

/// Whether there is a scheduler at all. Read by [`preempt`] on the interrupt
/// path, where taking the lock to find out would be its own problem.
static READY: AtomicBool = AtomicBool::new(false);

/// The running task's id, for the fault reporter -- which must not take the
/// scheduler lock, because the code it is reporting on might hold it.
static CURRENT_ID: AtomicU64 = AtomicU64::new(0);

pub fn current_id() -> TaskId {
    TaskId(CURRENT_ID.load(Ordering::Relaxed))
}

/// Adopt the boot context as the first task.
///
/// # Safety
/// Call once, after the heap exists.
pub unsafe fn init(stack: (u64, u64)) {
    let boot = Box::new(unsafe { Task::adopt_current("boot", stack) });
    CURRENT_ID.store(boot.id.0, Ordering::Relaxed);
    *SCHEDULER.lock() = Some(Scheduler {
        tasks: alloc::vec![boot],
        current: 0,
        switches: 0,
    });
    READY.store(true, Ordering::Relaxed);
}

pub fn spawn(name: &str, entry: extern "C" fn(u64), argument: u64) -> Result<TaskId, SpawnError> {
    // Built outside the run-queue lock, because `Task::new` maps pages and so
    // takes `KERNEL_SPACE`. Nesting the two would invent a lock order for no
    // reason.
    let task = Box::new(Task::new(name, entry, argument)?);
    let id = task.id;

    let mut guard = SCHEDULER.lock();
    guard
        .as_mut()
        .expect("scheduler used before init")
        .tasks
        .push(task);
    Ok(id)
}

/// `(tasks, still runnable, switches so far)`.
pub fn census() -> (usize, usize, u64) {
    let guard = SCHEDULER.lock();
    match guard.as_ref() {
        Some(scheduler) => (
            scheduler.tasks.len(),
            scheduler
                .tasks
                .iter()
                .filter(|task| task.state != State::Exited)
                .count(),
            scheduler.switches,
        ),
        None => (0, 0, 0),
    }
}

impl Scheduler {
    /// Pick a successor, or `None` to stay where we are.
    ///
    /// Returning the current task is not the same as returning `None`, and the
    /// difference is not academic: `switch_to` reads its `load` argument before
    /// it writes through `save`, so switching to yourself restores a
    /// continuation that has already been consumed. The first time, `rsp` is
    /// still zero and it is a loud fault on an unusable stack; every time after
    /// it is a plausible stale frame and it is silent.
    fn pick_next(&mut self) -> Option<(*mut u64, u64)> {
        let from = self.current;
        let count = self.tasks.len();

        let mut chosen = None;
        for step in 1..=count {
            let candidate = (from + step) % count;
            if candidate != from && self.tasks[candidate].state == State::Runnable {
                chosen = Some(candidate);
                break;
            }
        }
        let to = chosen?;

        if self.tasks[from].state == State::Running {
            self.tasks[from].state = State::Runnable;
        }
        self.tasks[to].state = State::Running;
        self.current = to;
        self.switches += 1;

        CURRENT_ID.store(self.tasks[to].id.0, Ordering::Relaxed);
        let stack = self.tasks[to].stack;
        backtrace::set_current_stack(stack.0, stack.1);

        // Through the `Box`, so the pointer survives the `Vec` growing.
        let save = &raw mut self.tasks[from].rsp;
        let load = self.tasks[to].rsp;
        Some((save, load))
    }
}

/// Choose a successor and switch to it.
fn schedule() {
    // Cleared before the lock is taken, which is what makes the guard's
    // `reenable` false and stops its drop from reopening the window below.
    let resume_with_interrupts = cpu::interrupts_enabled();
    cpu::disable_interrupts();

    let switch = {
        let mut guard = SCHEDULER.lock();
        guard.as_mut().and_then(Scheduler::pick_next)
    };

    if let Some((save, load)) = switch {
        unsafe { switch::switch_to(save, load) };
    }

    // Reached whenever something switches back here, which may be much later
    // and inside another task's call to this function. The flag is ours because
    // it is on our stack.
    if resume_with_interrupts {
        unsafe { cpu::enable_interrupts() };
    }
}

/// Give up the rest of this task's turn.
pub fn yield_now() {
    schedule();
}

/// Give up the CPU because the timer said so.
///
/// # Safety
/// Only from the timer arm of `trap::dispatch`, and only after the
/// end-of-interrupt. Acknowledging afterwards would never happen: `switch_to`
/// does not return for a whole scheduling round, so the in-service bit would
/// stay set, the processor priority would stay raised, and no further timer
/// interrupt would ever be delivered. Preemption would work exactly once.
pub unsafe fn preempt() {
    if !READY.load(Ordering::Relaxed) {
        return;
    }
    schedule();
}

/// Stop running this task, for good.
pub fn exit() -> ! {
    {
        let mut guard = SCHEDULER.lock();
        if let Some(scheduler) = guard.as_mut() {
            let current = scheduler.current;
            scheduler.tasks[current].state = State::Exited;
        }
    }
    schedule();
    unreachable!("an exited task was scheduled again")
}

/// Runs when nothing else can.
///
/// The `hlt` here is guarded rather than unconditional, and phase 5's note
/// about `sleep` is why. A `hlt` waits for an interrupt, and the failure this
/// phase is most likely to have is one that stops interrupts arriving -- at
/// which point halting turns a named test failure into a harness timeout that
/// reports "the kernel never reported". So this only halts once it has watched
/// the tick advance, and otherwise gives the CPU back and lets somebody else
/// find the problem.
pub extern "C" fn idle(_: u64) {
    let mut last = crate::time::ticks();
    loop {
        let now = crate::time::ticks();
        if now != last {
            last = now;
            cpu::halt();
        }
        yield_now();
    }
}
