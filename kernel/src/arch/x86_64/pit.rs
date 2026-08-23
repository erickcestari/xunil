//! The 8254 programmable interval timer.
//!
//! Obsolete, present on every x86 machine, and the only clock here whose rate
//! is known without asking anything else. That is what it is for: the local
//! APIC timer runs at the bus clock, which is not discoverable, so it has to be
//! measured against something. This is the something.
//!
//! Channel 2 rather than channel 0. Channel 0's output is wired to IRQ0, and
//! measuring has to work before any interrupt is welcome; channel 2's gate is
//! controlled by software through port 0x61 and its output is readable from the
//! same port, so a measurement can be started and watched without an interrupt
//! controller existing at all.

use super::port::Port;

/// The crystal, in hertz. 105/88 MHz, for reasons that were about NTSC colour
/// subcarriers in 1981 and have been carried forward ever since.
pub const FREQUENCY: u32 = 1_193_182;

const CHANNEL_0: Port<u8> = Port::new(0x40);
const CHANNEL_2: Port<u8> = Port::new(0x42);
const COMMAND: Port<u8> = Port::new(0x43);

/// Bit 0 gates channel 2, bit 1 drives the speaker, bit 5 reads channel 2's
/// output. The speaker bit is why this port is worth being careful with.
const CONTROL: Port<u8> = Port::new(0x61);
const GATE: u8 = 1 << 0;
const SPEAKER: u8 = 1 << 1;
const OUTPUT: u8 = 1 << 5;

/// Channel 2, access low byte then high, mode 0, binary.
///
/// Mode 0 counts down as soon as the count is written, with the gate already
/// high, and raises its output at zero. Mode 1 looks equally suitable and is a
/// trap: it is hardware-*retriggerable*, so writing a count does not start it
/// and the output never rises. A calibration loop polling for that waits
/// forever, which the harness reports as a two-minute timeout and "the kernel
/// never reported".
const CHANNEL_2_ONESHOT: u8 = 0b1011_0000;

/// Channel 0, low then high, mode 3 (square wave), binary.
const CHANNEL_0_PERIODIC: u8 = 0b0011_0110;

/// The largest interval one 16-bit count can express: 65535 / 1193182 s.
pub const MAX_INTERVAL_US: u32 = 54_925;

/// Run channel 2 for `microseconds` and call `sample` when it starts and again
/// when it stops.
///
/// Returns whether the measurement completed. A `false` means the counter never
/// reported terminal count, which is a broken or absent PIT -- and is returned
/// rather than waited on, because the alternative is a hang with no output.
///
/// # Safety
/// Touches the timer and the speaker port.
pub unsafe fn measure(microseconds: u32, mut sample: impl FnMut(Phase)) -> bool {
    debug_assert!(microseconds <= MAX_INTERVAL_US);
    let count = ((FREQUENCY as u64 * microseconds as u64) / 1_000_000) as u16;

    unsafe {
        // Gate high, speaker off. Leaving the speaker bit set would make this
        // audible, which is a memorable way to find out you got it wrong.
        let control = CONTROL.read();
        CONTROL.write((control & !SPEAKER) | GATE);

        COMMAND.write(CHANNEL_2_ONESHOT);
        sample(Phase::Start);
        CHANNEL_2.write(count as u8);
        CHANNEL_2.write((count >> 8) as u8);

        // Bounded. An unbounded poll here is the difference between a failure
        // that says what happened and a run that dies at the harness timeout.
        // The bound is generous: enough iterations to cover the interval many
        // times over even under emulation.
        let mut spins = 0u64;
        let limit = 1_000_000u64 + microseconds as u64 * 10_000;
        while CONTROL.read() & OUTPUT == 0 {
            spins += 1;
            if spins > limit {
                CONTROL.write(control);
                return false;
            }
            core::hint::spin_loop();
        }
        sample(Phase::Stop);

        CONTROL.write(control);
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Start,
    Stop,
}

/// Run channel 0 at `hz`, whose output is IRQ0.
///
/// # Safety
/// Only meaningful once something is prepared to handle IRQ0.
pub unsafe fn start_periodic(hz: u32) {
    let divisor = (FREQUENCY / hz) as u16;
    unsafe {
        COMMAND.write(CHANNEL_0_PERIODIC);
        CHANNEL_0.write(divisor as u8);
        CHANNEL_0.write((divisor >> 8) as u8);
    }
}
