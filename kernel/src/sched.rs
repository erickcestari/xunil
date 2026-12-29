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
use core::time::Duration;

use crate::arch::x86_64::{cpu, gdt};
use crate::backtrace;
use crate::memory::paging::{self, AddressSpace};
use crate::memory::{self, Frame, Page, VirtAddr};
use crate::process::Process;
use crate::sync::IrqSpinLock;
use crate::task::{SpawnError, State, Task, TaskId, switch};

struct Scheduler {
    /// Boxed, and clippy is wrong about it here.
    ///
    /// `Vec<Task>` moves its elements when it grows, and `switch_to` is handed
    /// a `*mut u64` pointing into the `rsp` field of the task being left. A
    /// `spawn` reallocating mid-switch would leave that pointer aimed at freed
    /// memory or at a different task's field -- and nothing faults, because it
    /// is still heap, so it surfaces as an unrelated crash much later. The
    /// indirection is what pins the `Task` while a pointer into it is live.
    #[allow(clippy::vec_box)]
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

/// The running task's id.
///
/// An atomic rather than a lookup because two callers must not take the
/// scheduler lock: the fault reporter, whose subject might be holding it, and
/// anything already inside another critical section.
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

/// Put a loaded program on the run queue, to be entered in ring 3.
///
/// Separate from [`spawn`] because the two take incomparable things. A kernel
/// task is a function pointer, which is an address in *this* address space; a
/// process is an entry point in an address space that is not this one, and no
/// Rust type can express that. Trying to unify them would mean a function
/// pointer that must not be called.
pub fn spawn_user(name: &str, process: Process) -> Result<TaskId, SpawnError> {
    let task = Box::new(Task::user(name, process)?);
    let id = task.id;

    let mut guard = SCHEDULER.lock();
    guard
        .as_mut()
        .expect("spawn before the scheduler exists")
        .tasks
        .push(task);
    Ok(id)
}

/// Run `f` over each task's name and state, for the boot report.
pub fn for_each(mut f: impl FnMut(TaskId, &str, State)) {
    let guard = SCHEDULER.lock();
    if let Some(scheduler) = guard.as_ref() {
        for task in &scheduler.tasks {
            f(task.id, &task.name, task.state);
        }
    }
}

/// `(tasks, still alive, blocked, switches so far)`.
///
/// Blocked is counted separately because it is the failure this phase makes
/// available: a task parked forever looks exactly like a task with nothing to
/// do, and the only difference on screen is this number not coming down.
pub fn census() -> (usize, usize, usize, u64) {
    let guard = SCHEDULER.lock();
    match guard.as_ref() {
        Some(scheduler) => (
            scheduler.tasks.len(),
            scheduler
                .tasks
                .iter()
                .filter(|task| task.state != State::Exited)
                .count(),
            scheduler
                .tasks
                .iter()
                .filter(|task| task.state == State::Blocked)
                .count(),
            scheduler.switches,
        ),
        None => (0, 0, 0, 0),
    }
}

/// Block until `ready` produces something.
///
/// The only way to block, deliberately: the interesting part is not the state
/// change but the window around it, and a second caller open-coding it would
/// get that window wrong.
///
/// # The lost wakeup
///
/// The condition is checked, found false, and then -- before the state can
/// become `Blocked` -- the interrupt that would have satisfied it arrives,
/// wakes nobody, and is gone. The task then blocks on something that has
/// already happened, and parks forever. Nothing faults, nothing prints, and the
/// machine looks perfectly healthy while doing nothing.
///
/// `IF` is clear from the check to the switch, so the interrupt cannot land in
/// the gap. Not a lock, because the house invariant in `sync` is that no lock is
/// ever held across a context switch -- and this switches on purpose.
///
/// `ready` runs with interrupts off and must be short. It will typically take a
/// lock, which is fine: `IrqSpinLock` restores the flag it found, which here is
/// clear.
pub fn wait_until<T>(mut ready: impl FnMut() -> Option<T>) -> T {
    loop {
        let reenable = cpu::interrupts_enabled();
        cpu::disable_interrupts();

        if let Some(value) = ready() {
            if reenable {
                unsafe { cpu::enable_interrupts() };
            }
            return value;
        }

        // Still off, and has been since `ready` said no.
        let parked = block_current();

        if reenable {
            unsafe { cpu::enable_interrupts() };
        }

        // Nothing else was runnable, so `schedule` had nowhere to go and this
        // task is still on the CPU with its state put back. Interrupts are on
        // again by now, so an event can still arrive -- this degrades to a busy
        // wait rather than to a hang, which is the right way round. It cannot
        // happen while the idle task exists, and the idle task is spawned
        // unconditionally; this is here for the boot where it is not.
        if !parked {
            core::hint::spin_loop();
        }
    }
}

/// [`wait_until`], but gives up with `None` once [`time::uptime`] reaches
/// `deadline`.
///
/// [`time::uptime`]: crate::time::uptime
pub fn wait_until_deadline<T>(
    deadline: Duration,
    mut ready: impl FnMut() -> Option<T>,
) -> Option<T> {
    wait_until(|| {
        if let Some(value) = ready() {
            return Some(Some(value));
        }
        if crate::time::uptime() >= deadline {
            return Some(None);
        }
        // Again on every check, because waking up clears it.
        NEXT_DEADLINE.fetch_min(nanoseconds(deadline), Ordering::Relaxed);
        None
    })
}

/// The earliest deadline a blocked task waits for, in nanoseconds of uptime.
static NEXT_DEADLINE: AtomicU64 = AtomicU64::new(u64::MAX);

/// Wakes the tasks if a deadline has passed. Called on every tick.
pub fn wake_expired() {
    if nanoseconds(crate::time::uptime()) >= NEXT_DEADLINE.load(Ordering::Relaxed) {
        NEXT_DEADLINE.store(u64::MAX, Ordering::Relaxed);
        wake_all();
    }
}

fn nanoseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Mark the current task blocked and give the CPU away.
///
/// Returns whether it actually switched. `false` means the run queue had
/// nothing else to offer, in which case the state is put back rather than left
/// `Blocked` -- a task marked blocked that is still running would never be
/// chosen again by anything.
fn block_current() -> bool {
    {
        let mut guard = SCHEDULER.lock();
        let Some(scheduler) = guard.as_mut() else {
            return false;
        };
        let current = scheduler.current;
        scheduler.tasks[current].state = State::Blocked;
    }

    schedule();

    let mut guard = SCHEDULER.lock();
    let Some(scheduler) = guard.as_mut() else {
        return false;
    };
    let current = scheduler.current;
    // Woken tasks come back `Running` because `pick_next` set them so on the
    // way in. Still `Blocked` here means `schedule` never switched.
    if scheduler.tasks[current].state == State::Blocked {
        scheduler.tasks[current].state = State::Running;
        return false;
    }
    true
}

/// Make every blocked task runnable.
///
/// Safe from an interrupt handler: it takes one lock, briefly, and the lock is
/// interrupt-safe so the handler cannot have interrupted a holder.
///
/// **Every** blocked task, rather than the ones waiting on whatever happened.
/// Tracking that wants a set of ids per waitable thing, and the obvious
/// representation -- a 64-bit mask, one bit per task -- is quietly wrong here:
/// `MAX_TASKS` is documented as a limit on how many tasks a fault dump can
/// *name* by arithmetic, not on how many can exist, so a task numbered 64 would
/// be dropped from the set and sleep forever.
///
/// Waking everything needs no structure at all, and `wait_until` already
/// rechecks its own condition and blocks again if it was not the one meant. The
/// cost is one spurious round trip per blocked task per event, which with a
/// keyboard and a handful of tasks is not measurable. It stops being free with
/// many waiters, and that is the point at which to write the set.
pub fn wake_all() {
    let mut guard = SCHEDULER.lock();
    let Some(scheduler) = guard.as_mut() else {
        return;
    };
    for task in &mut scheduler.tasks {
        if task.state == State::Blocked {
            task.state = State::Runnable;
        }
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
    fn pick_next(&mut self) -> Option<Switch> {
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

        Some(Switch {
            // Through the `Box`, so the pointer survives the `Vec` growing.
            save: &raw mut self.tasks[from].rsp,
            load: self.tasks[to].rsp,
            // Resolved here, while the scheduler lock is held and the `Task` is
            // in hand, rather than by handing `schedule` a borrow of the
            // `AddressSpace` -- `Frame` is `Copy`, so nothing about a process's
            // tables outlives this lock. Editing an address space from under
            // the scheduler lock would put `SCHEDULER` above `KERNEL_SPACE`,
            // and that is the one lock order this kernel does not have.
            root: self.tasks[to]
                .space
                .as_ref()
                .map_or_else(memory::kernel_root_uncontended, AddressSpace::root),
            kernel_rsp: stack.1,
        })
    }
}

/// Everything `schedule` needs to leave one task and arrive in another.
struct Switch {
    /// Where to store the outgoing task's `rsp`.
    save: *mut u64,
    /// The incoming task's saved `rsp`.
    load: u64,
    /// The PML4 the incoming task runs on.
    root: Frame,
    /// Top of the incoming task's kernel stack, for the TSS.
    kernel_rsp: u64,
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

    if let Some(switch) = switch {
        unsafe {
            // Both before `switch_to`, and both safe to do here despite still
            // being on the outgoing task's stack: that stack is in the kernel's
            // half, which every tree maps identically, so the instruction after
            // the `mov cr3` is exactly where it was.
            gdt::set_kernel_stack(switch.kernel_rsp);
            paging::activate_root(switch.root);
            switch::switch_to(switch.save, switch.load);
        }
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

/// How a task finished.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExitStatus {
    /// It asked to stop, with this code.
    Code(u64),
    /// It was killed by a fault it was not allowed to cause.
    Fault,
}

impl ExitStatus {
    /// The shared crate's shape, so both shells and the syscall agree.
    pub const fn encode(self) -> u64 {
        match self {
            Self::Code(code) => xnuil_shell::Exit::Code(code).encode(),
            Self::Fault => xnuil_shell::Exit::Fault.encode(),
        }
    }
}

/// How many exits are remembered for somebody to collect.
///
/// The alternative is leaving the status on the `Task`, and that is the zombie
/// problem: the reaper cannot free a task until its status has been read, and
/// nothing reads the ones nobody waited for -- so they accumulate as corpses
/// rather than as leaked frames, which is not an improvement.
///
/// A bounded ring instead. The reaper frees immediately and a waiter reads
/// afterwards, at the price of a status being forgotten if sixteen other things
/// exit first. That is a real limit and it is this one: a shell that waits for
/// the program it just started will never see it.
const REMEMBERED_EXITS: usize = 16;

static EXITS: IrqSpinLock<ExitRing> = IrqSpinLock::new(ExitRing::new());

struct ExitRing {
    slots: [Option<(TaskId, ExitStatus)>; REMEMBERED_EXITS],
    next: usize,
}

impl ExitRing {
    const fn new() -> Self {
        Self {
            slots: [None; REMEMBERED_EXITS],
            next: 0,
        }
    }

    fn record(&mut self, id: TaskId, status: ExitStatus) {
        self.slots[self.next] = Some((id, status));
        self.next = (self.next + 1) % REMEMBERED_EXITS;
    }

    fn take(&mut self, id: TaskId) -> Option<ExitStatus> {
        let slot = self
            .slots
            .iter()
            .position(|entry| matches!(entry, Some((who, _)) if *who == id))?;
        self.slots[slot].take().map(|(_, status)| status)
    }
}

/// Wait for a task to finish, and collect how it went.
///
/// Blocks properly. The status is removed as it is read, so a second wait on the
/// same id blocks forever rather than answering twice -- which is the right way
/// round: a second waiter is a bug, and one that hangs is easier to find than
/// one that gets a plausible answer.
pub fn wait_for_exit(id: TaskId) -> ExitStatus {
    wait_until(|| EXITS.lock().take(id))
}

/// Stop running this task, for good.
pub fn exit(status: ExitStatus) -> ! {
    crate::socket::close_all(current_id());
    // Off until the switch. A tick after the state changes would switch away
    // for good, before `wake_all` tells the waiter.
    cpu::disable_interrupts();
    {
        let mut guard = SCHEDULER.lock();
        if let Some(scheduler) = guard.as_mut() {
            let current = scheduler.current;
            scheduler.tasks[current].state = State::Exited;
            EXITS.lock().record(scheduler.tasks[current].id, status);
        }
    }

    // Before the switch, because after it there is no "before" -- this task
    // never runs again. Without it the reaper and anything in `wait_for_exit`
    // are only re-checked when somebody presses a key, which is a shell that
    // hangs after the program it started has already finished.
    wake_all();

    // Checked here because the race itself almost never shows up in a test.
    assert!(
        !cpu::interrupts_enabled(),
        "a task exited with interrupts on: a tick could stop it before it wakes its waiter",
    );
    schedule();
    unreachable!("an exited task was scheduled again")
}

/// Lift one finished task out of the run queue.
///
/// Returns it rather than freeing it, because freeing takes `KERNEL_SPACE` and
/// the run-queue lock is held here. `spawn` makes the same argument in the other
/// direction: it builds the task outside the lock because mapping takes
/// `KERNEL_SPACE`, and unmapping has exactly the same constraint.
fn take_exited() -> Option<Box<Task>> {
    let mut guard = SCHEDULER.lock();
    let scheduler = guard.as_mut()?;

    let index = scheduler
        .tasks
        .iter()
        .position(|task| task.state == State::Exited)?;

    // A task is only `Exited` once it has switched away, so `current` is
    // somebody else by the time anything can see this. Cheaper to assert than
    // to reason about every time.
    assert!(
        index != scheduler.current,
        "reaping the task that is running",
    );

    // `current` is an index, so removing anything before it moves it. This is
    // the reason nothing was ever removed from this `Vec` until now.
    if index < scheduler.current {
        scheduler.current -= 1;
    }
    Some(scheduler.tasks.remove(index))
}

/// Frees what exited tasks left behind.
///
/// Phase 6's Wants predicted this task and said why it has to be one: a task
/// cannot free the stack it is standing on, so somebody else has to, and
/// "somebody else" needs to be woken when there is work. Phase 8 built the
/// waking.
pub extern "C" fn reaper(_: u64) {
    loop {
        let task = wait_until(take_exited);

        // Out here, with no lock held. The unmap takes `KERNEL_SPACE` and the
        // drop takes the allocator and the heap.
        let (low, high) = task.stack;
        let pages = ((high - low) / Page::SIZE) as usize;
        let freed = unsafe { memory::unmap_pages(Page::containing(VirtAddr::new(low)), pages) };
        debug_assert_eq!(freed, pages, "a task stack was not fully mapped");

        if let Some(slot) = task.slot {
            // After the unmap, never before. A slot handed back while its stack
            // is still mapped is a slot the next spawn maps *again*, on top of
            // pages that are already there.
            crate::task::release_slot(slot);
        }

        REAPED.fetch_add(1, Ordering::Relaxed);
        // And this is where the address space goes, if it had one.
        drop(task);
    }
}

/// Tasks freed. Rises where `census`'s total falls.
pub static REAPED: AtomicU64 = AtomicU64::new(0);

/// Runs when nothing else can.
///
/// The `hlt` here is guarded rather than unconditional, and phase 5's note
/// about `sleep` is why. A `hlt` waits for an interrupt, and the failure this
/// phase is most likely to have is one that stops interrupts arriving -- at
/// which point halting turns a named test failure into a harness timeout that
/// reports "the kernel never reported". So this only halts once it has watched
/// the tick advance, and otherwise gives the CPU back and lets somebody else
/// find the problem.
/// Whether an interrupt is still in service, and so `hlt` would be a stop.
///
/// The third condition on idle's halt, and the one this phase made necessary.
/// An in-service bit that is never cleared raises the processor priority and
/// stops the local APIC delivering anything at or below it -- including the
/// timer, since the keyboard's vector `0x21` and the timer's `0x20` are in the
/// same priority class. So a missing end-of-interrupt anywhere takes the clock
/// with it, and idle then halts waiting for a tick that cannot come.
///
/// The other two conditions cannot see this. "The tick advanced" is a fact
/// about the past, and it is true exactly once after the timer dies -- which is
/// once too many, because that halt is the one that never returns.
///
/// Only the local APIC is asked. The 8259 has a readable in-service register
/// too, behind an OCW3, and the fallback path can wedge the same way; it is not
/// read here, and that is a gap rather than a decision that path does not need
/// one.
fn interrupt_in_service() -> bool {
    crate::arch::x86_64::apic::is_enabled() && crate::arch::x86_64::apic::in_service() != 0
}

pub extern "C" fn idle(_: u64) {
    let mut last = crate::time::ticks();
    loop {
        let now = crate::time::ticks();
        // Two conditions, and both were learned rather than reasoned. The tick
        // must have moved, or a timer that never worked leaves nothing to wake
        // us. And interrupts must be *on*: `hlt` with `IF` clear is not a wait,
        // it is a stop, and there is no way out of it.
        //
        // The second one was found by injecting the bug it guards against --
        // building new tasks with `IF` clear in their initial frame, to check
        // that the case which tests for that could fail. It could; but idle
        // reached a `hlt` it could not return from first, and the suite died at
        // the harness timeout instead of naming anything.
        if now != last && cpu::interrupts_enabled() && !interrupt_in_service() {
            last = now;
            cpu::halt();
        }
        yield_now();
    }
}
