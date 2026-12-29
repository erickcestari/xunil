//! `xsh`, running in the kernel.
//!
//! The shell itself -- the editor, the builtins, what `mem` prints -- is in
//! `xnuil-shell`, which the ring-3 program links too. What is here is the half
//! that cannot be shared: a [`Host`] whose methods are function calls, and the
//! task that drives it.
//!
//! # Why the builtins do not call `report`
//!
//! `report.rs` prints all of these numbers already, and almost none of it is
//! reusable. `report_frames` allocates a frame and hands it back, `report_heap`
//! grows a thousand-element `Vec`, `report_paging` maps and unmaps a page, and
//! `report_tables` takes an `int3` -- because the house rule is that a boot
//! which prints a number should have proved the thing behind it works. That is
//! right once at boot and wrong every time somebody types `mem`.
//!
//! So the builtins read the same statistics functions and share the formatting
//! rather than the reporters.

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

use xnuil_shell::{ClockInfo, Editor, Exit, Host, MemoryInfo, Outcome, PeekError, TaskInfo};

use crate::machine::Machine;
use crate::memory::{self, VirtAddr};
use crate::task::State;
use crate::{console, heap, input, print, println, sched, time};

/// Command lines run to completion.
///
/// The one observable a self-test has. Everything the shell does goes to the
/// console, which a test cannot read back -- so this is what makes "a key was
/// typed and a command ran" an assertion rather than something to look at.
pub static COMMANDS: AtomicU64 = AtomicU64::new(0);

/// Read eight bytes, by asking the page tables first.
///
/// A walk rather than a fault-guarded load, and the difference is what it can
/// say when the answer is no. `fault::recover` would turn a bad address into a
/// silent zero; `translate` distinguishes "that is not a canonical address" from
/// "nothing maps it", which is the whole value of a `peek` to somebody
/// debugging. It also cannot fault at all, so there is no recovery to get right.
pub fn peek(address: u64) -> Result<u64, PeekError> {
    let addr = VirtAddr::new(address);
    if !addr.is_canonical() {
        return Err(PeekError::NonCanonical);
    }
    // Both ends, because eight bytes from the last address of a page reach into
    // the next one -- which may be mapped by nothing.
    if memory::translate(addr).is_none() || memory::translate(VirtAddr::new(address + 7)).is_none()
    {
        return Err(PeekError::Unmapped);
    }
    // Unaligned on purpose: an address typed by a person is not going to be
    // aligned, and x86 does not care.
    Ok(unsafe { (address as *const u64).read_unaligned() })
}

/// The kernel's side of the boundary the shell is written against.
///
/// Holds the `Machine` because `mem` wants the memory map and nothing else in
/// the kernel can reach it: `run` owns it by value for the life of the boot, so
/// a task can only be handed a reference.
struct Kernel {
    machine: &'static Machine,
}

impl fmt::Write for Kernel {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        print!("{text}");
        Ok(())
    }
}

impl Host for Kernel {
    fn backspace(&mut self) {
        console::backspace();
    }

    fn move_left(&mut self) {
        console::move_left();
    }

    fn clear(&mut self) {
        console::clear();
    }

    fn memory(&mut self) -> Option<MemoryInfo> {
        let frames = memory::stats();
        let (heap_used, heap_size, heap_live) = heap::stats();
        Some(MemoryInfo {
            frames_total: frames.total as u64,
            frames_free: frames.free as u64,
            heap_used: heap_used as u64,
            heap_size: heap_size as u64,
            heap_live: heap_live as u64,
            page_tables: memory::table_frames() as u64,
        })
    }

    fn task(&mut self, index: usize) -> Option<TaskInfo> {
        task_info(index)
    }

    fn clock(&mut self) -> ClockInfo {
        ClockInfo {
            uptime_us: time::uptime().as_micros() as u64,
            ticks: time::ticks(),
            source: clock_source(),
        }
    }

    fn peek(&mut self, address: u64) -> Result<u64, PeekError> {
        peek(address)
    }

    fn hand_over(&mut self) -> Result<(), &'static str> {
        hand_over(self.machine)
    }

    fn spawn(&mut self, name: &str) -> Result<Exit, &'static str> {
        run_program_by_name(name)
    }

    fn shutdown(&mut self) -> &'static str {
        crate::power::off()
    }

    fn where_am_i(&self) -> &'static str {
        "ring 0"
    }
}

/// Row `index` of the task table.
///
/// Shared with `SYS_INFO`, so the two shells see the same rows in the same
/// order rather than two walks that agree by coincidence.
pub fn task_info(index: usize) -> Option<TaskInfo> {
    {
        let mut found = None;
        let mut seen = 0;

        // `for_each` is the only way in, and it holds the run-queue lock across
        // the callback -- so the callback copies and gets out. Printing from
        // inside it would take the console lock under the scheduler's, which
        // `report::tasks` already does and which is not an order worth spreading.
        sched::for_each(|id, name, state| {
            if seen == index {
                let mut info = TaskInfo {
                    id: id.0,
                    state: match state {
                        State::Runnable => 0,
                        State::Running => 1,
                        State::Blocked => 2,
                        State::Exited => 3,
                    },
                    name_len: 0,
                    name: [0; 16],
                };
                let bytes = name.as_bytes();
                let len = bytes.len().min(info.name.len());
                info.name[..len].copy_from_slice(&bytes[..len]);
                info.name_len = len as u8;
                found = Some(info);
            }
            seen += 1;
        });
        found
    }
}

/// Which timer is running, as `ClockInfo` encodes it.
pub fn clock_source() -> u8 {
    match time::source() {
        time::Source::Apic => 1,
        time::Source::Pit => 2,
        time::Source::None => 0,
    }
}

/// Start a program from the initramfs and wait for it to finish.
///
/// The whole of what phase 10 was for. It was not possible before, and not for
/// want of a builtin: every program left its address space, its stack and its
/// place in the task arena behind, so running one twice leaked twice and
/// running sixty-five ever panicked the kernel.
pub fn run_program_by_name(name: &str) -> Result<Exit, &'static str> {
    let id = spawn_named(name)?;

    Ok(match sched::wait_for_exit(id) {
        sched::ExitStatus::Code(code) => Exit::Code(code),
        sched::ExitStatus::Fault => Exit::Fault,
    })
}

/// Start a program without waiting, for `SYS_SPAWN`.
///
/// Split out of [`run_program`] because ring 3 has to spawn and wait in two
/// calls: a syscall that blocked until the child finished would be a syscall
/// that cannot be interrupted, and the shell would have no way to notice
/// anything else in the meantime.
pub fn spawn_named(name: &str) -> Result<crate::task::TaskId, &'static str> {
    let (ptr, len) = (
        INITRD_PTR.load(Ordering::Relaxed),
        INITRD_LEN.load(Ordering::Relaxed),
    );
    if ptr == 0 {
        return Err("no initramfs");
    }
    // Published once at boot from the `Machine`, which a syscall cannot reach.
    // The region is `MemoryKind::Initrd`, which `reclaim` never touches, so it
    // is as static as the kernel image.
    let initrd = unsafe { core::slice::from_raw_parts(ptr as *const u8, len as usize) };

    let Some(image) = crate::initrd::find(initrd, name) else {
        return Err("no such program");
    };
    let process = crate::process::Process::load(image).map_err(|_| "will not load")?;
    sched::spawn_user(name, process).map_err(|_| "no room for another task")
}

/// The initramfs, for the paths that have no `Machine` in hand.
///
/// Two atomics rather than a lock, because the only writer is `main` at boot and
/// the readers are syscalls: a lock would be a lock a `SYS_SPAWN` could contend
/// for, to read a value that never changes.
static INITRD_PTR: AtomicU64 = AtomicU64::new(0);
static INITRD_LEN: AtomicU64 = AtomicU64::new(0);

/// # Safety
/// Call once, at boot, with the `Machine`'s own slice.
pub unsafe fn publish_initrd(initrd: &'static [u8]) {
    INITRD_PTR.store(initrd.as_ptr() as u64, Ordering::Relaxed);
    INITRD_LEN.store(initrd.len() as u64, Ordering::Relaxed);
}

/// Load `xsh` out of the initramfs and give it the console.
fn hand_over(machine: &'static Machine) -> Result<(), &'static str> {
    let Some(image) = crate::initrd::find(machine.initrd, "xsh") else {
        return Err("no xsh in the initramfs");
    };

    let process = crate::process::Process::load(image).map_err(|_| "xsh will not load")?;
    sched::spawn_user("xsh", process).map_err(|_| "no room for another task")?;
    Ok(())
}

/// The shell task.
///
///
/// `argument` is a `&'static Machine`, which is the only way to get one into a
/// task: `sched::spawn` carries a single `u64` and the `Machine` lives on
/// `run`'s frame for the life of the boot.
///
/// # Safety
/// Spawned only by `main`, and only with a pointer it leaked itself.
pub extern "C" fn xsh(argument: u64) {
    let machine: &'static Machine = unsafe { &*(argument as *const Machine) };
    let mut host = Kernel { machine };
    let mut editor = Editor::new();

    println!();
    println!("xsh. `help` for the commands.");

    loop {
        print!("xnuil> ");
        let line = loop {
            let key = input::read();
            if let Some(line) = editor.feed(key, &mut host) {
                break line;
            }
        };

        // The borrow of `editor` ends with the line, so the builtins can take
        // `host` again.
        let line: &str = line;
        let outcome = xnuil_shell::run(line, &mut host);
        COMMANDS.fetch_add(1, Ordering::Relaxed);
        if outcome == Outcome::Done {
            println!("xsh: the console is ring 3's now.");
            return;
        }
    }
}
