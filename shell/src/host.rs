//! Everything a builtin needs that depends on where it is running.

use core::fmt::Write;

/// What `mem` reports. `#[repr(C)]` because a syscall carries one across.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct MemoryInfo {
    pub frames_total: u64,
    pub frames_free: u64,
    pub heap_used: u64,
    pub heap_size: u64,
    pub heap_live: u64,
    pub page_tables: u64,
}

/// One row of `ps`.
///
/// The name is a fixed array rather than a pointer, because the alternative is
/// a second syscall to fetch the bytes and a lifetime that spans the two.
/// Sixteen is longer than any name this kernel gives a task.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TaskInfo {
    pub id: u64,
    pub state: u8,
    pub name_len: u8,
    pub name: [u8; 16],
}

impl TaskInfo {
    pub fn name(&self) -> &str {
        let len = (self.name_len as usize).min(self.name.len());
        core::str::from_utf8(&self.name[..len]).unwrap_or("?")
    }

    pub const fn state_name(&self) -> &'static str {
        match self.state {
            0 => "runnable",
            1 => "running",
            2 => "blocked",
            3 => "exited",
            _ => "?",
        }
    }
}

/// What `uptime` reports.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct ClockInfo {
    pub uptime_us: u64,
    pub ticks: u64,
    /// Index into the timer source names; see `time::Source`.
    pub source: u8,
}

/// How a program finished.
///
/// A fault is not an exit code, and squashing it into one loses the distinction
/// that matters most when a program does not do what you expected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Exit {
    Code(u64),
    Fault,
}

impl Exit {
    /// Pack into a `u64` so a syscall can return one.
    ///
    /// A tag above the code rather than a reserved code, because every code is
    /// a real answer: a program is allowed to exit 255, and picking one to mean
    /// "faulted" would make that program indistinguishable from a crash.
    pub const FAULT: u64 = 1 << 32;

    pub const fn encode(self) -> u64 {
        match self {
            Self::Code(code) => code & 0xffff_ffff,
            Self::Fault => Self::FAULT,
        }
    }

    pub const fn decode(word: u64) -> Self {
        if word & Self::FAULT != 0 {
            Self::Fault
        } else {
            Self::Code(word & 0xffff_ffff)
        }
    }
}

/// Why an address could not be read.
///
/// Three answers rather than one, because `peek` is a debugging tool and "no"
/// is not a useful thing for one to say. Which of the three it is locates the
/// mistake: a typo, an address in the wrong half, or a page that is simply not
/// there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PeekError {
    /// Bits 63:48 do not match bit 47, so the CPU would reject it outright.
    NonCanonical,
    /// Nothing maps it.
    Unmapped,
    /// Mapped, but not to this privilege level.
    Refused,
}

/// The machine, as a builtin is allowed to see it.
///
/// `Write` is a supertrait so builtins can `write!` rather than build strings:
/// there is no `format!` anywhere in this project, deliberately, because every
/// caller is a print that would drop the allocation a line later.
pub trait Host: Write {
    /// Erase the character before the cursor, and leave the cursor on it.
    fn backspace(&mut self);

    /// Move the cursor one cell left without erasing anything.
    ///
    /// Distinct from [`backspace`](Self::backspace) and the distinction is the
    /// whole of redrawing: after reprinting the tail of a line, the cursor has
    /// to walk back over characters that are still there. Erasing on the way
    /// would rub out the line it had just drawn.
    fn move_left(&mut self);

    /// Blank the screen.
    fn clear(&mut self);

    fn memory(&mut self) -> Option<MemoryInfo>;

    /// Row `index` of the task table, or `None` past the end.
    fn task(&mut self, index: usize) -> Option<TaskInfo>;

    fn clock(&mut self) -> ClockInfo;

    /// Eight bytes at `address`.
    fn peek(&mut self, address: u64) -> Result<u64, PeekError>;

    /// Hand the console over to the ring-3 shell.
    ///
    /// Only the kernel-mode shell can do this, so the default is to say so
    /// rather than to leave the builtin out: a program that cannot find `ring3`
    /// and a program that is already in ring 3 want different messages.
    fn hand_over(&mut self) -> Result<(), &'static str> {
        Err("already in ring 3")
    }

    /// Run a program from the initramfs and wait for it to finish.
    ///
    /// Defaulted for the same reason `hand_over` is: an implementation that
    /// cannot do it wants to say so in its own words rather than have the
    /// builtin disappear.
    fn spawn(&mut self, name: &str) -> Result<Exit, &'static str> {
        let _ = name;
        Err("cannot start programs from here")
    }

    /// Turn the machine off. Returns only if that failed, with the reason.
    fn shutdown(&mut self) -> &'static str {
        "cannot turn the machine off from here"
    }

    /// Where this shell is running, for the prompt and for `help`.
    fn where_am_i(&self) -> &'static str;
}
