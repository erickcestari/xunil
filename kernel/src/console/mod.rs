//! The kernel's output, fanned out to every device that can carry it.
//!
//! One `println!` reaches both the serial port and the framebuffer, so nothing
//! written later has to care which consoles exist. Serial comes up first and
//! never goes away; the framebuffer joins once the bootloader's description of
//! it has been validated.

pub mod font;
pub mod framebuffer;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt::{self, Write};

use xnuil_boot_info::FramebufferInfo;

use crate::drivers::serial::SerialPort;
use crate::sync::IrqSpinLock;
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

    fn framebuffer_len(&self) -> Option<usize> {
        self.framebuffer.as_ref().map(Framebuffer::len)
    }

    pub fn framebuffer_size(&self) -> Option<(usize, usize)> {
        self.framebuffer.as_ref().map(Framebuffer::dimensions)
    }

    pub fn has_serial(&self) -> bool {
        self.serial.is_some()
    }

    /// Where the framebuffer's cursor is, as `(column, row)`.
    ///
    /// See [`Framebuffer::cursor`]: for the tests, and only for them.
    #[cfg(feature = "selftest")]
    pub fn cursor(&self) -> Option<(usize, usize)> {
        self.framebuffer.as_ref().map(Framebuffer::cursor)
    }

    /// Move the cursor one cell left without erasing.
    ///
    /// The other half of what a redraw needs. A terminal moves on a bare `\x08`
    /// and erases nothing, which is exactly the behaviour wanted here -- so the
    /// serial side is the one byte, and only the framebuffer needs telling.
    pub fn move_left(&mut self) {
        if let Some(serial) = &mut self.serial {
            let _ = serial.write_str("\x08");
        }
        if let Some(fb) = &mut self.framebuffer {
            fb.move_left();
        }
    }

    /// Erase the character before the cursor, on both consoles.
    ///
    /// One method rather than a byte through `write_str`, because the two halves
    /// need different bytes to mean the same thing. The framebuffer moves its
    /// own cursor and repaints the cell; a terminal on the other end of the
    /// serial line needs `BS space BS` -- the bare backspace only moves, so
    /// without the middle two bytes the character stays on screen while the
    /// cursor sits on top of it.
    pub fn backspace(&mut self) {
        if let Some(serial) = &mut self.serial {
            let _ = serial.write_str("\x08 \x08");
        }
        if let Some(fb) = &mut self.framebuffer {
            fb.backspace();
        }
    }

    /// Blank the screen and put the cursor back at the top.
    ///
    /// The serial half gets the ANSI sequence for the same thing, because "the
    /// framebuffer is now empty" has no meaning down a wire and a shell that
    /// clears one of its two consoles is worse than one that clears neither.
    pub fn clear(&mut self) {
        if let Some(serial) = &mut self.serial {
            let _ = serial.write_str("\x1b[2J\x1b[H");
        }
        if let Some(fb) = &mut self.framebuffer {
            fb.clear();
        }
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

/// Interrupt-safe, and it is the only lock in the kernel that has to be.
///
/// `trap::dispatch` prints -- for a stray vector, and for every fault -- so a
/// handler can reach this lock. With a plain `SpinLock` that means an interrupt
/// arriving while any code holds the console spins forever against itself. With
/// this one the question does not arise: while the console is held, `IF` is
/// clear, so the handler cannot arrive at all.
pub static CONSOLE: IrqSpinLock<Console> = IrqSpinLock::new(Console::new());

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

#[cfg(feature = "selftest")]
pub fn cursor() -> Option<(usize, usize)> {
    CONSOLE.lock().cursor()
}

/// Erase the character before the cursor. See [`Console::backspace`].
pub fn backspace() {
    CONSOLE.lock().backspace();
}

/// Move the cursor left without erasing. See [`Console::move_left`].
pub fn move_left() {
    CONSOLE.lock().move_left();
}

/// Blank the screen. See [`Console::clear`].
pub fn clear() {
    CONSOLE.lock().clear();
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

/// Give the framebuffer console a copy of the screen in RAM.
///
/// Returns whether it got one: there may be no framebuffer, and the allocation
/// may fail on a panel big enough that a copy of it does not fit in the heap.
/// Neither is fatal -- the console works without this, more slowly.
///
/// The allocation deliberately happens **outside** the console lock. Failing to
/// allocate panics, the panic path seizes the console and locks it again, and
/// two live `&mut Console` at once is undefined behaviour rather than merely
/// untidy. `try_reserve` keeps it from getting that far, and doing it out here
/// means even a panic from somewhere else in the expression is safe.
///
/// The buffer is primed from the framebuffer rather than filled with
/// background, because by the time there is a heap the screen already has the
/// boot report on it. See `Framebuffer::attach_back_buffer`.
pub fn enable_back_buffer() -> Option<u64> {
    let len = CONSOLE.lock().framebuffer_len()?;

    let mut storage: Vec<u32> = Vec::new();
    if storage.try_reserve_exact(len).is_err() {
        return None;
    }
    storage.resize(len, 0);
    let storage: &'static mut [u32] = Box::leak(storage.into_boxed_slice());

    let mut console = CONSOLE.lock();
    let fb = console.framebuffer.as_mut()?;

    // Read what is already on screen into it, and time it. This is the one
    // place the kernel reads the framebuffer rather than writing it, so the
    // number is the only direct measure of how expensive that direction is on
    // whatever this is running on -- which is the entire premise of having a
    // back buffer at all.
    let start = crate::arch::x86_64::cpu::rdtsc();
    storage.copy_from_slice(fb.front_snapshot());
    let cycles = crate::arch::x86_64::cpu::rdtsc() - start;

    fb.attach_back_buffer(storage);
    Some(cycles)
}

/// Whether the back buffer still matches the screen, or `None` if there is no
/// back buffer to check.
pub fn back_buffer_agrees() -> Option<bool> {
    CONSOLE.lock().framebuffer.as_ref()?.back_buffer_agrees()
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
