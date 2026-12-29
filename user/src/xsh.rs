//! `xsh`, running in ring 3.
//!
//! The same shell as the kernel's. `xnuil-shell` holds the editor, the builtins
//! and everything they print; what is here is a [`Host`] whose methods are
//! syscalls where the kernel's are function calls, which is the whole of the
//! difference between the two.
//!
//! What it cannot do is the interesting part. `peek` at a kernel address answers
//! in the kernel-mode shell and is refused here -- not by anything in this file,
//! but by `uaccess::validate` on the other side of `syscall`, which is phase 7's
//! boundary made visible to somebody typing.

#![no_std]
#![no_main]

mod sys;

use core::fmt;

use xnuil_shell::{ClockInfo, Editor, Exit, Host, Key, MemoryInfo, Outcome, PeekError, TaskInfo};

struct Syscalls;

impl fmt::Write for Syscalls {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        // `write` is capped at 256 bytes a call, so a long line is several.
        // Looping here rather than in the kernel keeps that a property of the
        // syscall rather than of every caller.
        let mut bytes = text.as_bytes();
        while !bytes.is_empty() {
            let sent = sys::write(bytes);
            if sent <= 0 {
                return Err(fmt::Error);
            }
            bytes = &bytes[sent as usize..];
        }
        Ok(())
    }
}

impl Syscalls {
    /// Ask the kernel for one record and reinterpret the bytes.
    ///
    /// `#[repr(C)]` on both sides is what makes this sound: the layout is fixed
    /// by the ABI rather than by the compiler, and both sides are built from the
    /// same struct definition in `xnuil-shell`.
    fn record<T: Copy>(&mut self, kind: u64, index: u64) -> Option<T> {
        let mut bytes = [0u8; 64];
        let want = size_of::<T>();
        if want > bytes.len() {
            return None;
        }
        let written = sys::info(kind, index, &mut bytes[..want]);
        if written != want as i64 {
            return None;
        }
        Some(unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<T>()) })
    }
}

impl Host for Syscalls {
    fn backspace(&mut self) {
        // The console does the right thing with these on both of its halves,
        // which is exactly why phase 9 taught the framebuffer what `\x08` means
        // rather than leaving it to each caller.
        let _ = sys::write(b"\x08 \x08");
    }

    fn move_left(&mut self) {
        let _ = sys::write(b"\x08");
    }

    fn clear(&mut self) {
        let _ = sys::clear();
    }

    fn memory(&mut self) -> Option<MemoryInfo> {
        self.record(sys::INFO_MEMORY, 0)
    }

    fn task(&mut self, index: usize) -> Option<TaskInfo> {
        self.record(sys::INFO_TASK, index as u64)
    }

    fn clock(&mut self) -> ClockInfo {
        self.record(sys::INFO_CLOCK, 0).unwrap_or(ClockInfo {
            uptime_us: 0,
            ticks: 0,
            source: 0,
        })
    }

    fn peek(&mut self, address: u64) -> Result<u64, PeekError> {
        match sys::peek(address) {
            // The kernel gives one error code for every kind of bad pointer,
            // deliberately: telling ring 3 which would tell it something about
            // the kernel's layout it has no business knowing. So this is the one
            // place the two shells genuinely say different things.
            -2 => Err(PeekError::Refused),
            value => Ok(value as u64),
        }
    }

    fn spawn(&mut self, name: &str) -> Result<Exit, &'static str> {
        // Two calls, not one. A syscall that blocked until the child finished
        // could not be interrupted, and the shell would have no way to notice
        // anything else while it waited.
        let id = sys::spawn(name);
        if id < 0 {
            return Err("will not start");
        }
        Ok(Exit::decode(sys::wait(id as u64) as u64))
    }

    fn shutdown(&mut self) -> &'static str {
        let _ = sys::shutdown();
        "the kernel could not"
    }

    fn where_am_i(&self) -> &'static str {
        "ring 3"
    }
}

#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.start")]
pub extern "C" fn _start() -> ! {
    let mut host = Syscalls;
    let mut editor = Editor::new();

    let _ = sys::write(b"\nxsh, and this time in ring 3. `help` for the commands.\n");

    loop {
        let _ = sys::write(b"xnuil$ ");
        let line = loop {
            // `read` blocks in the kernel, so this costs nothing while nobody
            // is typing -- the task is off the run queue, not spinning.
            let Some(key) = Key::decode(sys::read()) else {
                continue;
            };
            if let Some(line) = editor.feed(key, &mut host) {
                break line;
            }
        };

        let line: &str = line;
        if xnuil_shell::run(line, &mut host) == Outcome::Done {
            break;
        }
    }

    sys::exit(0)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    sys::exit(101)
}
