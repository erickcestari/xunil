//! What time it is, and how to wait.
//!
//! # Two clocks, and why
//!
//! A tick counter cannot be the clock. The local APIC has one pending bit per
//! vector, so two expiries with `IF` clear collapse into one delivered
//! interrupt and the second tick is gone -- not late, gone. This is the phase
//! that turns interrupts on and it is also the phase that holds `IF` clear
//! around a console scroll, which phase 4 measured at 790k cycles under KVM and
//! 32M under TCG. Under emulation that is several ticks lost every time the
//! screen moves, and any `uptime` built on counting would read low by however
//! much the kernel had printed.
//!
//! So the wall clock is the timestamp counter, which does not care about `IF`,
//! and the tick counter answers a different question: is the timer actually
//! firing? Phase 6 wants the tick for preemption and does not want the clock.
//!
//! Keeping both is also the only diagnosis for a missed end-of-interrupt. That
//! failure leaves the machine running normally with one class of interrupt
//! silently stopped -- and it looks exactly like `uptime` advancing while
//! `ticks` stands still.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use core::time::Duration;

use crate::arch::x86_64::{apic, cpu, pic, pit};

/// How often the tick fires. 1 kHz: fine enough for phase 6 to preempt on and
/// coarse enough that the handler's cost is noise.
pub const HZ: u32 = 1000;

/// How long the calibration window is. Long enough that the counters have
/// resolution, short enough to fit in one 16-bit PIT count.
const CALIBRATE_US: u32 = 10_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    None,
    /// The local APIC timer, acknowledged to the APIC.
    Apic,
    /// The 8254 on IRQ0 through the 8259, acknowledged to the PIC.
    Pit,
}

impl Source {
    const fn code(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Apic => 1,
            Self::Pit => 2,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Apic => "local apic timer",
            Self::Pit => "8254 on irq0",
        }
    }
}

static SOURCE: AtomicU8 = AtomicU8::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);

/// `rdtsc` when the clock started.
static TSC_BASE: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds per TSC tick, as a 32.32 fixed-point multiplier.
///
/// Fixed point rather than a division, for two reasons. `u64` nanoseconds times
/// a frequency overflows, and `overflow-checks` is on in release, so the naive
/// form is a panic a few seconds into uptime. And a `u128` division pulls in a
/// compiler-builtin routine on every call to something that should be a
/// multiply and a shift.
static TSC_MULT: AtomicU64 = AtomicU64::new(0);

/// Measured frequencies, for the boot report.
static APIC_HZ: AtomicU64 = AtomicU64::new(0);
static TSC_HZ: AtomicU64 = AtomicU64::new(0);

pub fn source() -> Source {
    match SOURCE.load(Ordering::Relaxed) {
        1 => Source::Apic,
        2 => Source::Pit,
        _ => Source::None,
    }
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

pub fn frequencies() -> (u64, u64) {
    (
        APIC_HZ.load(Ordering::Relaxed),
        TSC_HZ.load(Ordering::Relaxed),
    )
}

/// Time since the clock started.
///
/// From the timestamp counter, not from [`ticks`] -- see the module docs.
pub fn uptime() -> Duration {
    let mult = TSC_MULT.load(Ordering::Relaxed);
    if mult == 0 {
        return Duration::ZERO;
    }
    let elapsed = cpu::rdtsc().wrapping_sub(TSC_BASE.load(Ordering::Relaxed));
    Duration::from_nanos(((elapsed as u128 * mult as u128) >> 32) as u64)
}

/// Called from the trap dispatcher for whichever vector the timer landed on.
///
/// Allocates nothing, prints nothing, takes no lock. That is a hard requirement
/// rather than an efficiency note: this runs on the interrupted stack, and the
/// budget for an interrupt frame there is a couple of hundred bytes.
///
/// # Safety
/// Only from the handler for the running timer's vector.
pub unsafe fn on_tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);

    // Acknowledged to whichever controller actually delivered it. Keying this
    // off the vector number instead would send the APIC an end-of-interrupt for
    // something the PIC delivered, which retires an unrelated in-service bit.
    match source() {
        Source::Apic => unsafe { apic::end_of_interrupt() },
        Source::Pit => unsafe { pic::end_of_interrupt(0) },
        Source::None => {}
    }
}

/// Measure both clocks against one PIT window, then start ticking.
///
/// # Safety
/// Call once, with interrupts disabled, after `apic::init` has either succeeded
/// or reported why not.
pub unsafe fn init() -> Source {
    let use_apic = apic::is_enabled();

    let mut apic_start = 0u32;
    let mut tsc_start = 0u64;
    let mut apic_ticks = 0u32;
    let mut tsc_ticks = 0u64;

    if use_apic {
        unsafe { apic::start_measuring() };
    }

    // One window, three readings. The APIC timer and the timestamp counter are
    // sampled at the same two instants, so a slow or descheduled emulator
    // stretches both equally and the ratio survives.
    let completed = unsafe {
        pit::measure(CALIBRATE_US, |phase| match phase {
            pit::Phase::Start => {
                // Only when there is an APIC to read. Its registers are MMIO at
                // an address that is zero until `apic::init` maps them, so an
                // unguarded read here is a null dereference -- which is exactly
                // what the fallback path did the first time it ran.
                if use_apic {
                    apic_start = apic::measured();
                }
                tsc_start = cpu::rdtsc();
            }
            pit::Phase::Stop => {
                if use_apic {
                    apic_ticks = apic::measured().wrapping_sub(apic_start);
                }
                tsc_ticks = cpu::rdtsc().wrapping_sub(tsc_start);
            }
        })
    };

    if !completed || tsc_ticks == 0 {
        // No usable PIT means no calibration and no clock. Say so rather than
        // running a timer whose rate is a guess.
        SOURCE.store(0, Ordering::Relaxed);
        return Source::None;
    }

    let scale = 1_000_000u64 / (CALIBRATE_US as u64);
    let tsc_hz = tsc_ticks * scale;
    TSC_HZ.store(tsc_hz, Ordering::Relaxed);
    TSC_MULT.store(
        ((1_000_000_000u128 << 32) / tsc_hz as u128) as u64,
        Ordering::Relaxed,
    );
    TSC_BASE.store(cpu::rdtsc(), Ordering::Relaxed);

    let source = if use_apic && apic_ticks > 0 {
        let apic_hz = apic_ticks as u64 * scale * apic::DIVISOR as u64;
        APIC_HZ.store(apic_hz, Ordering::Relaxed);
        // The count is in divided ticks, which is what `measured` reports.
        unsafe { apic::start_periodic(apic_ticks * (1_000_000 / CALIBRATE_US) / HZ) };
        Source::Apic
    } else {
        unsafe {
            pit::start_periodic(HZ);
            pic::unmask(0);
        }
        Source::Pit
    };

    SOURCE.store(source.code(), Ordering::Relaxed);
    source
}

/// Wait at least `duration`.
///
/// At least, never exactly: the guarantee is a floor. It returns when the
/// timestamp counter says enough time has passed, so it is unaffected by
/// however many ticks were missed while something held interrupts off.
///
/// It yields rather than halting, which is the phase 6 version of a decision
/// phase 5 made the other way.
///
/// Phase 5 had it spin, because `hlt` waits for an interrupt and the bug most
/// likely at the time was one that stopped interrupts arriving -- a `sleep`
/// that halts then never returns, and the suite dies at the harness timeout
/// reporting "the kernel never reported" instead of naming a case. There is now
/// somewhere better to put the time than a spin loop, so the wait goes to
/// whoever else is runnable.
///
/// It still does not halt, and it still returns on a timestamp-counter
/// deadline. Both matter: the deadline means a dead timer costs accuracy rather
/// than liveness, and yielding to a scheduler that has nothing else to run is a
/// spin again rather than a stop. Only the idle task halts, and only after it
/// has watched the tick advance at least once.
pub fn sleep(duration: Duration) {
    let deadline = uptime() + duration;
    while uptime() < deadline {
        crate::sched::yield_now();
    }
}
