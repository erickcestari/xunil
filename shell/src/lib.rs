//! `xsh`: the parts of a shell that do not care what privilege level they run at.
//!
//! The roadmap asks for the shell twice -- "kernel-mode first, then a ring-3
//! ELF" -- and the two differ only in how they reach the machine. Where the
//! kernel calls `memory::stats()`, the program makes a syscall; where the kernel
//! calls `print!`, the program calls `write`. Everything else -- what Backspace
//! means, how a line is split into arguments, what `mem` prints -- is the same
//! in both, and this is where it lives.
//!
//! # Why a crate rather than two copies
//!
//! The house rule is to prefer a little duplication over the wrong abstraction,
//! and to wait for the third occurrence. This is the second, and it is the
//! exception the rule names: what would be duplicated is *knowledge* -- what
//! Backspace does at column zero, whether `0x` means hex -- rather than code
//! that happens to look alike. Two copies of that drift, and the drift is
//! invisible until somebody types the case that differs.
//!
//! `elf/` is the precedent: the bootloader and the kernel share a parser and
//! not a placement policy, for the same reason.
//!
//! # The `Host` trait is the whole of the difference
//!
//! Every privileged thing a builtin needs is a method on [`Host`]. The kernel's
//! implementation is function calls; the program's is syscalls; the self-tests'
//! captures output into a buffer, which is what makes the builtins testable
//! without a keyboard, a console, or a task.

#![no_std]

mod builtin;
mod editor;
mod host;
mod key;
mod parse;

pub use builtin::{HELP, Outcome, run};
pub use editor::{Editor, LINE_MAX};
pub use host::{ClockInfo, Exit, Host, MemoryInfo, PeekError, TaskInfo};
pub use key::Key;
pub use parse::{Args, parse_number, split_argv};
