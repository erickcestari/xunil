//! QEMU's debug-exit device.
//!
//! `-device isa-debug-exit,iobase=0xf4,iosize=0x04` makes a write to port `0xf4`
//! terminate the emulator with status `(value << 1) | 1`. The low bit is always
//! set, so status 0 is unreachable and the codes below are chosen to be
//! recognisable: `just test` maps them back to a normal shell exit status.
//!
//! Writing to the port is harmless when the device is absent, so nothing here
//! needs to be conditional on how the kernel was launched.

use super::cpu;
use crate::arch::x86_64::port::Port;

const DEBUG_EXIT: Port<u32> = Port::new(0xf4);

/// Leaves QEMU with status 33.
pub const EXIT_SUCCESS: u32 = 0x10;
/// Leaves QEMU with status 35.
pub const EXIT_FAILURE: u32 = 0x11;

pub fn exit(code: u32) -> ! {
    unsafe { DEBUG_EXIT.write(code) };
    // Only reached when the device is not present, which means this kernel was
    // booted normally rather than under `just test`. Halting is the right
    // answer there; running on would be worse.
    cpu::halt_forever()
}
