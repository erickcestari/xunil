//! The I/O APIC: where an external interrupt is told which vector to become.
//!
//! The local APIC in [`super::apic`] is per-CPU and handles what the CPU raises
//! for itself -- its own timer, its own errors. Everything on a wire goes
//! through one of these instead, and until this phase the kernel had none
//! programmed, because the only interrupt it wanted came from the local APIC's
//! timer.
//!
//! # Why the 8259 is not an option here
//!
//! `apic::init` masks `LVT_LINT0`, with the comment that it is "the point at
//! which the kernel has decided it will not be using the 8259". `LINT0` in
//! ExtINT delivery is the wire by which the legacy controller reaches a CPU
//! whose local APIC is enabled, and masking it cuts that wire. So on a machine
//! with a MADT there is no fallback to fall back to: either the I/O APIC is
//! programmed or the keyboard is unreachable.
//!
//! On the `acpi=off` path there is no MADT, the local APIC is never enabled at
//! all, and the 8259 talks to the CPU directly. That is a different route
//! rather than a degraded one, and `drivers::ps2` picks between them.
//!
//! # Registers
//!
//! Two, at `+0x00` and `+0x10`: write a register number to `IOREGSEL`, then read
//! or write `IOWIN`. Every register is 32 bits, and a redirection entry is two
//! of them -- so programming one is four accesses and is not atomic, which is
//! why the mask is set before the vector and cleared after.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::acpi;
use crate::memory::addr::PhysAddr;
use crate::memory::table::{Caching, Flags};
use crate::memory::{self, Page, VirtAddr};

const IOREGSEL: u64 = 0x00;
const IOWIN: u64 = 0x10;

const REG_VERSION: u32 = 0x01;
/// Redirection entry `n` is registers `0x10 + 2n` and `0x10 + 2n + 1`.
const REG_REDIRECTION: u32 = 0x10;

/// Bit 16 of the low half. Set means the entry delivers nothing.
const MASKED: u32 = 1 << 16;
/// Bit 15: level-triggered rather than edge.
const LEVEL: u32 = 1 << 15;
/// Bit 13: active low rather than active high.
const ACTIVE_LOW: u32 = 1 << 13;

// Variants carry context that is read through `Debug` on the failure path.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum Error {
    /// No MADT, or a MADT that described no I/O APIC.
    NotDescribed,
    /// The register window could not be made uncacheable.
    Mapping,
    /// No I/O APIC covers the requested global system interrupt.
    NoController(u32),
    /// The controller covers the GSI but reports fewer entries than that.
    OutOfRange(u32),
}

/// Where the register window is, or zero before [`init`].
static BASE: AtomicU64 = AtomicU64::new(0);
/// The lowest GSI this controller is responsible for.
static GSI_BASE: AtomicU64 = AtomicU64::new(0);
/// How many redirection entries it has.
static ENTRIES: AtomicU64 = AtomicU64::new(0);

/// How an interrupt should be delivered, once somebody has decided.
#[derive(Clone, Copy, Debug)]
pub struct Route {
    pub gsi: u32,
    pub vector: u8,
    pub level: bool,
    pub active_low: bool,
}

/// Map the register window and learn how many entries it has.
///
/// Programs nothing. Every entry a live machine has is already masked by the
/// firmware, and unmasking one before anything handles its vector is how a
/// device gets to interrupt into `unexpected` forever.
///
/// # Safety
/// Call once, with interrupts disabled, after `acpi::init` and after the heap.
pub unsafe fn init() -> Result<(), Error> {
    let Some(controller) = acpi::first_io_apic() else {
        return Err(Error::NotDescribed);
    };

    let address = controller.address as u64;

    // Uncacheable *before* the first access, not after -- the same order
    // `apic::init` documents. The other way round leaves write-back cache lines
    // aliasing a device, and the window is already in the direct map as part of
    // a 2 MiB write-back page, so this splits it rather than creating it.
    let page = Page::containing(VirtAddr::from_phys(PhysAddr::new(address)));
    if unsafe { memory::protect(page, Flags::WRITABLE, Caching::Uncached) }.is_err() {
        return Err(Error::Mapping);
    }

    let base = page.start().as_u64() + (address & 0xfff);
    BASE.store(base, Ordering::Relaxed);
    GSI_BASE.store(controller.gsi_base as u64, Ordering::Relaxed);

    // Bits 23:16 of the version register are the index of the *last* entry, so
    // the count is one more. Reading it rather than assuming 24 is the
    // difference between a bounds check that means something and one that
    // repeats an assumption.
    let entries = ((unsafe { read(REG_VERSION) } >> 16) & 0xff) + 1;
    ENTRIES.store(entries as u64, Ordering::Relaxed);
    Ok(())
}

/// Whether [`init`] found and mapped a controller.
pub fn is_present() -> bool {
    BASE.load(Ordering::Relaxed) != 0
}

/// How many redirection entries the controller has, and where they start.
pub fn coverage() -> (u32, u32) {
    (
        GSI_BASE.load(Ordering::Relaxed) as u32,
        ENTRIES.load(Ordering::Relaxed) as u32,
    )
}

/// Where an ISA IRQ actually arrives, and how.
///
/// Identity unless the firmware says otherwise, which it routinely does: QEMU
/// puts IRQ0 on GSI 2. Assuming identity happens to be right for the keyboard
/// on every machine anyone is likely to run this on, which is exactly what makes
/// it worth not assuming -- the bug would be invisible here and fatal on the
/// next device.
///
/// The flag encoding is two two-bit fields, and zero means "whatever the bus
/// does". For ISA that is edge-triggered and active high, which is also what a
/// keyboard is.
pub fn route_for_irq(irq: u8, vector: u8) -> Route {
    const POLARITY: u16 = 0b11;
    const ACTIVE_LOW_FLAG: u16 = 0b11;
    const TRIGGER: u16 = 0b11 << 2;
    const LEVEL_FLAG: u16 = 0b11 << 2;

    let found = acpi::source_override(irq);
    let (gsi, flags) = match found {
        Some(over) => (over.gsi, over.flags),
        None => (irq as u32, 0),
    };

    Route {
        gsi,
        vector,
        active_low: flags & POLARITY == ACTIVE_LOW_FLAG,
        level: flags & TRIGGER == LEVEL_FLAG,
    }
}

/// Program a redirection entry and unmask it.
///
/// Physical destination mode, fixed delivery, to the APIC id in `destination` --
/// which for a kernel with one CPU is the only one there is. Logical
/// destination and the lowest-priority delivery mode exist for spreading
/// interrupts across CPUs and have nothing to offer here.
///
/// # Safety
/// Only once `route.vector` is a vector `trap::dispatch` handles. An unmasked
/// entry pointing at an unclaimed vector interrupts into `unexpected` as fast as
/// the device can raise it.
pub unsafe fn program(route: Route, destination: u8) -> Result<(), Error> {
    let index = entry_index(route.gsi)?;

    // High half first, and the mask cleared last. Four separate 32-bit accesses
    // make up one entry, so between any two of them the entry is half-written;
    // writing the destination while the entry is still masked means the
    // half-written state never delivers anything.
    unsafe {
        write(REG_REDIRECTION + 2 * index + 1, (destination as u32) << 24);

        let mut low = route.vector as u32;
        if route.level {
            low |= LEVEL;
        }
        if route.active_low {
            low |= ACTIVE_LOW;
        }
        write(REG_REDIRECTION + 2 * index, low);
    }
    Ok(())
}

/// Read a redirection entry back, as `(low, high)`.
///
/// For the boot report and the self-tests. Programming an interrupt controller
/// is exactly the kind of thing that appears to work because nothing contradicts
/// it, and the register is the only witness.
pub fn redirection(gsi: u32) -> Result<(u32, u32), Error> {
    let index = entry_index(gsi)?;
    Ok(unsafe {
        (
            read(REG_REDIRECTION + 2 * index),
            read(REG_REDIRECTION + 2 * index + 1),
        )
    })
}

/// Whether the entry for `gsi` is currently masked.
pub fn is_masked(gsi: u32) -> bool {
    match redirection(gsi) {
        Ok((low, _)) => low & MASKED != 0,
        // Nothing to be unmasked by, which is the safe answer to give.
        Err(_) => true,
    }
}

fn entry_index(gsi: u32) -> Result<u32, Error> {
    let (base, entries) = coverage();
    if !is_present() || gsi < base {
        return Err(Error::NoController(gsi));
    }
    let index = gsi - base;
    if index >= entries {
        return Err(Error::OutOfRange(gsi));
    }
    Ok(index)
}

/// # Safety
/// [`init`] must have mapped the window.
unsafe fn read(register: u32) -> u32 {
    let base = BASE.load(Ordering::Relaxed);
    unsafe {
        core::ptr::write_volatile((base + IOREGSEL) as *mut u32, register);
        core::ptr::read_volatile((base + IOWIN) as *const u32)
    }
}

/// # Safety
/// As [`read`], and the register must be one that is writable.
unsafe fn write(register: u32, value: u32) {
    let base = BASE.load(Ordering::Relaxed);
    unsafe {
        core::ptr::write_volatile((base + IOREGSEL) as *mut u32, register);
        core::ptr::write_volatile((base + IOWIN) as *mut u32, value);
    }
}
