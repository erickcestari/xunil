//! Tasks: a kernel stack, a saved stack pointer, and a name.
//!
//! A task here is not much. It is a stack and the `rsp` that points into it
//! while the task is not running; everything else -- every register, the whole
//! call chain, and any interrupt frame that was on it when it was preempted --
//! lives on that stack rather than in this struct. That is what makes
//! [`switch::switch_to`] six pushes long.
//!
//! # Why each task needs its own stack
//!
//! `idt::ist_for` gives an interrupt stack to `#DF` and NMI and to nothing
//! else, so every other interrupt -- the timer included -- runs on whatever
//! stack was current. A preempted task's `TrapFrame` is therefore left on that
//! task's own stack and restored by that task's own `iretq` when it is resumed;
//! the scheduler never touches it, which is what the roadmap meant by
//! preemptive switching happening on the interrupt frame. Give two tasks one
//! stack and the second one's frame lands on top of the first one's.

pub mod switch;

use alloc::string::String;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::layout;
use crate::memory::paging::AddressSpace;
use crate::memory::table::{Caching, Flags};
use crate::memory::{self, Page, VirtAddr};
use crate::process::Process;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct TaskId(pub u64);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// Waiting for a turn.
    Runnable,
    /// The one task actually executing.
    Running,
    /// Waiting for something that is not the CPU.
    ///
    /// Distinct from `Runnable` in exactly one respect and it is the one that
    /// matters: the picker will not choose it. A task that yields in a loop
    /// until its condition holds is `Runnable` the whole time and burns every
    /// turn it is given; a blocked task costs nothing until something wakes it.
    ///
    /// The difference is invisible from outside unless somebody looks, which is
    /// why `for_each` reports it and why the tests assert on it rather than on
    /// "did the task make progress" -- that question has the same answer either
    /// way.
    Blocked,
    /// Returned from its entry point. Never scheduled again.
    Exited,
}

pub struct Task {
    pub id: TaskId,
    pub name: String,
    pub state: State,

    /// Where this task's stack pointer was when it stopped running.
    ///
    /// Meaningless while the task *is* running: `switch_to` writes it on the
    /// way out. That is also why the boot context can adopt itself without
    /// knowing anything -- the field is filled in the first time something
    /// switches away from it.
    pub rsp: u64,

    /// `(lowest, one past highest)` of the mapped stack, excluding the guard.
    pub stack: (u64, u64),

    /// Which place in the stack arena this task's kernel stack occupies.
    ///
    /// Distinct from `id`, which is unique for the life of the boot. A slot is
    /// reused as soon as the task holding it is reaped, so it says where the
    /// stack is and nothing about who the task was. `None` for the boot task,
    /// whose stack is the bootloader's and is not in the arena at all.
    pub slot: Option<usize>,

    /// The tree this task runs in, or `None` for the kernel's own.
    ///
    /// `None` means "the kernel's", not "whatever `cr3` happens to hold". The
    /// distinction only shows up once something else has changed `cr3`: a
    /// kernel task scheduled after a process would keep running on that
    /// process's tree, which works -- the upper half is identical -- right up
    /// until something reads `cr3` and believes the answer. `AddressSpace::
    /// active` does exactly that, and so the self-tests would quietly be
    /// interrogating a process's page tables.
    pub space: Option<AddressSpace>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug)]
pub enum SpawnError {
    /// No memory for a stack.
    OutOfMemory,
    /// Every place in the stack arena is taken. Unlike before, this is a
    /// statement about now rather than about the whole boot.
    NoSlot,
}

impl Task {
    /// Build a task around the stack that is already running.
    ///
    /// # Safety
    /// Call once, from the boot context, before anything switches.
    pub unsafe fn adopt_current(name: &str, stack: (u64, u64)) -> Self {
        Self {
            id: TaskId(NEXT_ID.fetch_add(1, Ordering::Relaxed)),
            name: String::from(name),
            state: State::Running,
            rsp: 0,
            stack,
            slot: None,
            space: None,
        }
    }

    /// Map a stack and lay out an initial frame that starts `entry`.
    pub fn new(name: &str, entry: extern "C" fn(u64), argument: u64) -> Result<Self, SpawnError> {
        let id = TaskId(NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let slot = take_slot(id).ok_or(SpawnError::NoSlot)?;

        // The guard page is the one this placement skips. Nothing maps it, so
        // nothing has to remember to unmap it, and a stack that grows past its
        // own bottom finds it.
        let (low, high) = stack_range(slot);

        let pages = layout::TASK_STACK_SIZE / Page::SIZE as usize;
        unsafe {
            memory::map_pages(
                Page::containing(VirtAddr::new(low)),
                pages,
                Flags::WRITABLE,
                Caching::WriteBack,
            )
        }
        .map_err(|_| {
            // The slot was taken before the stack was mapped, so a failure here
            // has to give it back. Otherwise the arena loses a place for every
            // spawn that runs out of frames, which is a leak that only shows up
            // on a machine already short of memory.
            release_slot(slot);
            SpawnError::OutOfMemory
        })?;

        let rsp = unsafe { switch::prepare(high, entry, argument) };

        Ok(Self {
            id,
            name: String::from(name),
            state: State::Runnable,
            rsp,
            stack: (low, high),
            slot: Some(slot),
            space: None,
        })
    }

    /// A task that runs in ring 3, in an address space of its own.
    ///
    /// It still gets a kernel stack out of the same arena, and that is the
    /// point rather than an implementation detail: a process is a task that
    /// happens to spend its time in ring 3, and every time it enters the kernel
    /// -- through a syscall, through a fault, through a timer interrupt -- it
    /// needs somewhere to be. `rsp0` and the per-CPU block both name this
    /// stack while it is running.
    pub fn user(name: &str, process: Process) -> Result<Self, SpawnError> {
        let id = TaskId(NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let slot = take_slot(id).ok_or(SpawnError::NoSlot)?;

        let (low, high) = stack_range(slot);
        let pages = layout::TASK_STACK_SIZE / Page::SIZE as usize;
        unsafe {
            memory::map_pages(
                Page::containing(VirtAddr::new(low)),
                pages,
                Flags::WRITABLE,
                Caching::WriteBack,
            )
        }
        .map_err(|_| {
            // The slot was taken before the stack was mapped, so a failure here
            // has to give it back. Otherwise the arena loses a place for every
            // spawn that runs out of frames, which is a leak that only shows up
            // on a machine already short of memory.
            release_slot(slot);
            SpawnError::OutOfMemory
        })?;

        let rsp = unsafe { switch::prepare_user(high, process.entry, process.stack_top) };

        Ok(Self {
            id,
            name: String::from(name),
            state: State::Runnable,
            rsp,
            stack: (low, high),
            slot: Some(slot),
            space: Some(process.space),
        })
    }
}

/// Which task's stack an address belongs to, if any.
///
/// The reason stacks sit at fixed offsets rather than wherever the mapper felt
/// like putting them. A fault dump can turn a `cr2` or an `rsp` into a task
/// number by arithmetic, with no lock taken and no list walked -- which matters
/// because the fault path must not take the scheduler's lock, the code it is
/// reporting on possibly being the thing holding it.
///
/// Answers for the guard page too: an address one page below a stack belongs to
/// that stack's task, and saying so is the whole point of a stack overflow
/// dump.
/// Two steps now, and only the first one used to exist.
///
/// Arithmetic gets as far as the *slot*, which is a place in the arena. Which
/// task is in that place is a fact about now, so it is one relaxed load -- still
/// no lock, which is the whole reason this function has the shape it does.
///
/// The alternative was to recycle `TaskId` itself and keep this one line long.
/// That would make a fault dump, a backtrace or a `ps` taken across a reaping
/// name a task that has since been replaced by a different one wearing the same
/// number, with nothing to tell them apart. Identity and placement are different
/// questions and this is where they stopped having the same answer.
pub fn stack_owner(address: u64) -> Option<TaskId> {
    let base = layout::TASK_STACKS.as_u64();
    let span = (layout::TASK_STACK_STRIDE * MAX_TASKS) as u64;
    if address < base || address >= base + span {
        return None;
    }
    let slot = ((address - base) / layout::TASK_STACK_STRIDE as u64) as usize;
    match SLOT_OWNER[slot].load(Ordering::Relaxed) {
        NO_OWNER => None,
        id => Some(TaskId(id)),
    }
}

/// How many tasks can exist at once.
///
/// It used to bound how many could ever be *spawned*, because the arena was
/// keyed on a monotonic id -- so the sixty-fifth spawn of a boot panicked
/// however many had exited. Now slots come back, and this means what everybody
/// already read it as.
pub const MAX_TASKS: usize = 64;

/// Who holds each slot, or [`NO_OWNER`].
///
/// Read from the fault path, which must not take a lock: the code it is
/// reporting on may be the thing holding one.
const NO_OWNER: u64 = u64::MAX;
#[allow(clippy::declare_interior_mutable_const)]
const UNOWNED: AtomicU64 = AtomicU64::new(NO_OWNER);
static SLOT_OWNER: [AtomicU64; MAX_TASKS] = [UNOWNED; MAX_TASKS];

/// Take a free slot, or `None` when every one is in use.
///
/// A linear scan of sixty-four atomics rather than a free list. Spawning is
/// rare, the array is one cache line per sixteen slots, and a free list would be
/// a second structure to keep consistent with this one -- which is the bug where
/// a slot is handed out twice and two tasks share a stack.
fn take_slot(id: TaskId) -> Option<usize> {
    (0..MAX_TASKS).find(|&slot| {
        SLOT_OWNER[slot]
            .compare_exchange(NO_OWNER, id.0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    })
}

/// Every slot that currently has a task in it.
///
/// Takes no lock, so it is safe from anywhere -- and is a snapshot, which is all
/// anything can have about a run queue that another task can change.
pub fn occupied_slots() -> impl Iterator<Item = usize> {
    (0..MAX_TASKS).filter(|&slot| SLOT_OWNER[slot].load(Ordering::Relaxed) != NO_OWNER)
}

/// Give a slot back. The stack must already be unmapped.
pub fn release_slot(slot: usize) {
    SLOT_OWNER[slot].store(NO_OWNER, Ordering::Relaxed);
}

/// Where slot `slot`'s stack is, without needing the task.
pub fn stack_range(slot: usize) -> (u64, u64) {
    let base = layout::TASK_STACKS.as_u64() + (slot * layout::TASK_STACK_STRIDE) as u64;
    let low = base + Page::SIZE;
    (low, low + layout::TASK_STACK_SIZE as u64)
}
