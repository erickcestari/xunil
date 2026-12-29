//! A device's interrupt line, whichever controller carries it.
//!
//! With ACPI that is the I/O APIC, and without it the 8259. The vector is the
//! same either way. Only the acknowledgement differs.

use core::sync::atomic::{AtomicU8, Ordering};

use super::{apic, ioapic, pic};

/// How many lines the 8259s have. PCI devices share the ones ISA leaves free.
const COUNT: u8 = 16;

/// How a line reaches the CPU.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    None,
    IoApic,
    Pic,
}

impl Route {
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::IoApic => "i/o apic",
            Self::Pic => "8259",
        }
    }
}

/// No controller can carry the line.
#[derive(Clone, Copy, Debug)]
pub struct NoRoute;

/// The vector `irq` arrives on.
pub const fn vector(irq: u8) -> u8 {
    assert!(irq < COUNT, "an irq is at most 15");
    pic::MASTER_BASE + irq
}

/// Lets `irq` through.
///
/// # Safety
/// `trap::dispatch` must handle [`vector`]`(irq)`, and acknowledge it with the
/// route this returns.
pub unsafe fn open(irq: u8) -> Result<Route, NoRoute> {
    if irq >= COUNT {
        return Err(NoRoute);
    }
    if ioapic::is_present() {
        let route = ioapic::route_for_irq(irq, vector(irq));
        if unsafe { ioapic::program(route, apic::id() as u8) }.is_ok() {
            return Ok(Route::IoApic);
        }
    }
    // With the local APIC on, `apic::init` has cut the 8259's wire to the CPU,
    // and a line opened there would never interrupt.
    if apic::is_enabled() {
        return Err(NoRoute);
    }
    unsafe { pic::unmask(irq) };
    Ok(Route::Pic)
}

/// # Safety
/// Only from the handler of `irq`, which arrived through `route`.
pub unsafe fn acknowledge(irq: u8, route: Route) {
    match route {
        Route::IoApic => unsafe { apic::end_of_interrupt() },
        Route::Pic => unsafe { pic::end_of_interrupt(irq) },
        Route::None => {}
    }
}

/// A [`Route`] that a handler can read while another task runs.
pub struct AtomicRoute(AtomicU8);

impl AtomicRoute {
    pub const fn none() -> Self {
        Self(AtomicU8::new(Route::None as u8))
    }

    pub fn store(&self, route: Route) {
        self.0.store(route as u8, Ordering::Relaxed);
    }

    pub fn load(&self) -> Route {
        const IO_APIC: u8 = Route::IoApic as u8;
        const PIC: u8 = Route::Pic as u8;
        match self.0.load(Ordering::Relaxed) {
            IO_APIC => Route::IoApic,
            PIC => Route::Pic,
            _ => Route::None,
        }
    }
}
