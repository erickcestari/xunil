//! The kernel's output, fanned out to every device that can carry it.
//!
//! One `println!` reaches both the serial port and the framebuffer, so nothing
//! written later has to care which consoles exist. Serial comes up first and
//! never goes away; the framebuffer joins once the bootloader's description of
//! it has been validated.

pub mod font;
pub mod framebuffer;

use core::fmt::{self, Write};

use xnuil_boot_info::FramebufferInfo;

use crate::drivers::serial::SerialPort;
use crate::sync::SpinLock;
use framebuffer::{Color, Framebuffer};

pub struct Console {
    serial: Option<SerialPort>,
    framebuffer: Option<Framebuffer>,
}

impl Console {
    const fn new() -> Self {
        Self {
            serial: None,
            framebuffer: None,
        }
    }

    pub fn set_color(&mut self, color: Color) {
        if let Some(fb) = &mut self.framebuffer {
            fb.set_foreground(color);
        }
    }

    pub fn framebuffer_size(&self) -> Option<(usize, usize)> {
        self.framebuffer.as_ref().map(Framebuffer::dimensions)
    }

    pub fn has_serial(&self) -> bool {
        self.serial.is_some()
    }
}

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if let Some(serial) = &mut self.serial {
            let _ = serial.write_str(s);
        }
        if let Some(fb) = &mut self.framebuffer {
            fb.write_str(s);
        }
        Ok(())
    }
}

pub static CONSOLE: SpinLock<Console> = SpinLock::new(Console::new());

/// Bring up the serial port. Call before anything that might print.
pub fn init_serial() -> bool {
    let mut port = SerialPort::com1();
    let present = port.init();
    CONSOLE.lock().serial = Some(port);
    present
}

/// Start mirroring output to the framebuffer.
///
/// # Safety
/// `info` must describe a framebuffer that is mapped and writable at
/// `info.address`.
pub unsafe fn init_framebuffer(info: FramebufferInfo) {
    if !info.is_present() {
        return;
    }
    CONSOLE.lock().framebuffer = Some(unsafe { Framebuffer::new(info) });
}

pub fn set_color(color: Color) {
    CONSOLE.lock().set_color(color);
}

// These take the lock and drop it before returning rather than handing out a
// guard. A caller holding a guard across a `println!` deadlocks against itself,
// and that is far too easy to write by accident.

pub fn framebuffer_size() -> Option<(usize, usize)> {
    CONSOLE.lock().framebuffer_size()
}

pub fn has_serial() -> bool {
    CONSOLE.lock().has_serial()
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments<'_>) {
    let _ = CONSOLE.lock().write_fmt(args);
}

/// Print a panic message, taking the console by force if necessary.
///
/// The panic may well have happened while the console lock was held. Breaking
/// the lock risks interleaved output; not breaking it guarantees a machine that
/// hangs without ever saying why. Everything here happens under one acquisition
/// so the colour change and the message cannot be separated.
#[doc(hidden)]
/// Take the console away from whoever is holding it.
///
/// For the fault and panic paths, and only for them. Those run *after*
/// something has already gone wrong, and the thing that went wrong may well
/// have been holding this lock: a page fault inside `Framebuffer::write_str`
/// leaves it held, and the reporter's first `println!` then spins on it
/// forever. That produces no output at all -- no message, no backtrace, no
/// reset in the QEMU log -- which is strictly the worst outcome available. The
/// machine is going to halt either way, so a stolen lock beats silence.
///
/// Safe to call when the lock is free; it stays free.
pub fn seize() {
    // A successful `try_lock` drops its guard immediately, which unlocks.
    if CONSOLE.try_lock().is_none() {
        unsafe { CONSOLE.force_unlock() };
    }
}

/// Stop writing to the framebuffer, for good.
///
/// For the fault path, when it discovers it faulted *while reporting a fault*.
/// On this kernel that almost always means the framebuffer mapping is the thing
/// that broke, and continuing to write to it is an infinite recursion that ends
/// in a triple fault and no output at all. Serial is port I/O: it cannot page
/// fault, so it is what survives.
///
/// Deliberately one-way. Anything able to turn this back on would be able to
/// turn it on during the fault it was invented for.
pub fn disable_framebuffer() {
    seize();
    CONSOLE.lock().framebuffer = None;
}

pub fn _print_panic(args: fmt::Arguments<'_>) {
    seize();
    let mut console = CONSOLE.lock();
    console.set_color(Color::RED);
    let _ = console.write_fmt(args);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::console::_print(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => { $crate::print!("{}\n", format_args!($($arg)*)) };
}
