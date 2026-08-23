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
use crate::memory::table::{Caching, Flags};
use crate::memory::{self, Page, VirtAddr};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct TaskId(pub u64);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// Waiting for a turn.
    Runnable,
    /// The one task actually executing.
    Running,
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

    /// Which stack slot, or `None` for the boot task, whose stack the
    /// bootloader mapped and which must not be confused for one of ours.
    slot: Option<usize>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug)]
pub enum SpawnError {
    /// No memory for a stack.
    OutOfMemory,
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
        }
    }

    /// Map a stack and lay out an initial frame that starts `entry`.
    pub fn new(name: &str, entry: extern "C" fn(u64), argument: u64) -> Result<Self, SpawnError> {
        let id = TaskId(NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let slot = id.0 as usize;

        // The guard page is the one this arithmetic skips. Nothing maps it, so
        // nothing has to remember to unmap it, and a stack that grows past its
        // own bottom finds it.
        let base = layout::TASK_STACKS.as_u64() + (slot * layout::TASK_STACK_STRIDE) as u64;
        let low = base + Page::SIZE;
        let high = low + layout::TASK_STACK_SIZE as u64;

        let pages = layout::TASK_STACK_SIZE / Page::SIZE as usize;
        unsafe {
            memory::map_pages(
                Page::containing(VirtAddr::new(low)),
                pages,
                Flags::WRITABLE,
                Caching::WriteBack,
            )
        }
        .map_err(|_| SpawnError::OutOfMemory)?;

        let rsp = unsafe { switch::prepare(high, entry, argument) };

        Ok(Self {
            id,
            name: String::from(name),
            state: State::Runnable,
            rsp,
            stack: (low, high),
            slot: Some(slot),
        })
    }

    /// The unmapped page below this task's stack. `None` for the boot task,
    /// whose guard the bootloader placed and phase 3 reproduced.
    pub fn guard_page(&self) -> Option<VirtAddr> {
        self.slot.map(|_| VirtAddr::new(self.stack.0 - Page::SIZE))
    }
}

/// Where task `id`'s stack would be, without needing the task.
///
/// Deterministic placement is what makes a fault dump legible: a `cr2` in this
/// range identifies which task overflowed by arithmetic alone.
pub fn stack_range(id: TaskId) -> (u64, u64) {
    let base = layout::TASK_STACKS.as_u64() + (id.0 as usize * layout::TASK_STACK_STRIDE) as u64;
    let low = base + Page::SIZE;
    (low, low + layout::TASK_STACK_SIZE as u64)
}
