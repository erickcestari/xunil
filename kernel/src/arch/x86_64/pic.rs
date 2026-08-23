//! The two 8259A interrupt controllers, and getting them out of the way.
//!
//! The kernel does not want them: the local APIC is a better controller in
//! every respect. But it cannot simply ignore them either, because the firmware
//! leaves them configured and a configured 8259 delivers interrupts at whatever
//! vectors it was last told to use.
//!
//! Those vectors are the problem. The PC convention, which is what OVMF's
//! legacy driver programs, puts the master's eight lines at 0x08 and the
//! slave's at 0x70. Vectors 8 through 15 are `#DF`, `#TS`, `#NP`, `#SS`, `#GP`,
//! `#PF` and two reserved slots -- so a timer interrupt arriving in that window
//! is delivered as a double fault, and `trap::dispatch` believes it. Under
//! `--features selftest` that is an immediate failure exit with a register dump
//! pointing at a stack overflow that never happened.
//!
//! So: remap first, *then* mask. Masking alone is not enough, for two separate
//! reasons. Something can be delivered between the two writes. And the 8259
//! answers a spurious acknowledge with base + 7 whether or not that line is
//! masked, so IRQ7 and IRQ15 can arrive from a controller that is masked shut.

use super::port::Port;

const MASTER_COMMAND: Port<u8> = Port::new(0x20);
const MASTER_DATA: Port<u8> = Port::new(0x21);
const SLAVE_COMMAND: Port<u8> = Port::new(0xa0);
const SLAVE_DATA: Port<u8> = Port::new(0xa1);

/// Where the master's eight lines land after the remap. Chosen as the first
/// vector past the 32 architectural exceptions.
pub const MASTER_BASE: u8 = 0x20;
/// And the slave's, immediately after.
pub const SLAVE_BASE: u8 = 0x28;

/// Begin initialisation; the low bit says a fourth control word follows.
const ICW1_INIT: u8 = 0x11;
/// 8086 mode. The alternative is MCS-80/85, which has not existed for decades
/// and is still the default the chip powers up in.
const ICW4_8086: u8 = 0x01;

/// An unused port to write to when the chip needs a moment.
///
/// The 8259 wants a short delay between initialisation words, and older parts
/// are slower than the bus. Port 0x80 is the POST diagnostic display -- writing
/// it has no effect anyone will see and takes about a microsecond.
fn io_wait() {
    const POST: Port<u8> = Port::new(0x80);
    unsafe { POST.write(0) };
}

/// Move both chips to `MASTER_BASE`/`SLAVE_BASE` and mask every line.
///
/// # Safety
/// Call once, with interrupts disabled. Reprogramming a live controller is a
/// window in which delivery is undefined.
pub unsafe fn remap_and_mask() {
    unsafe {
        // ICW1: start the sequence on both chips.
        MASTER_COMMAND.write(ICW1_INIT);
        io_wait();
        SLAVE_COMMAND.write(ICW1_INIT);
        io_wait();

        // ICW2: the vector each chip's line 0 maps to.
        MASTER_DATA.write(MASTER_BASE);
        io_wait();
        SLAVE_DATA.write(SLAVE_BASE);
        io_wait();

        // ICW3: how they are wired to each other. The master gets a bitmask of
        // which line has a slave on it; the slave gets that line's number. They
        // are the same fact written two different ways, which is the sort of
        // thing that makes this chip memorable.
        MASTER_DATA.write(1 << 2);
        io_wait();
        SLAVE_DATA.write(2);
        io_wait();

        // ICW4: 8086 mode.
        MASTER_DATA.write(ICW4_8086);
        io_wait();
        SLAVE_DATA.write(ICW4_8086);
        io_wait();

        mask_all();
    }
}

/// # Safety
/// Touches the controller.
pub unsafe fn mask_all() {
    unsafe {
        MASTER_DATA.write(0xff);
        SLAVE_DATA.write(0xff);
    }
}

/// Read back what each chip is masking, as `(master, slave)`.
pub fn masks() -> (u8, u8) {
    unsafe { (MASTER_DATA.read(), SLAVE_DATA.read()) }
}
