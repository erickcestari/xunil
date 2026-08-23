//! The local APIC.
//!
//! Reached through memory-mapped registers at the address the MADT reports,
//! conventionally 0xfee00000. That address is already inside the direct map --
//! the bootloader floors the mapped span at 4 GiB explicitly so the kernel can
//! find the APIC without building anything -- but it is mapped write-back like
//! the rest of it, which is wrong for device registers. `memory::protect`
//! re-flags the one page, splitting the 2 MiB page around it: the same path
//! phase 3 built for the framebuffer, used for the opposite memory type.
//!
//! Registers are 32 bits, naturally aligned, and accessed volatile. Never
//! wider: the interrupt command register is deliberately two separate 32-bit
//! halves, and a 64-bit store to it means something different from two 32-bit
//! stores.
//!
//! # What the firmware leaves behind
//!
//! Not nothing, and not anything specified. EDK2 uses the LAPIC timer for its
//! own startup timeouts, so the timer LVT and initial count arrive in an
//! unknown state. The task priority register may be nonzero, in which case
//! interrupts at or below that class are simply never delivered. And in-service
//! bits may be set from something acknowledged but never completed, which pins
//! the processor priority at that level forever. All three present as "the
//! timer does not fire" with nothing printed, so `init` clears all three rather
//! than assuming.

use core::sync::atomic::{AtomicU64, Ordering};

use super::cpu;
use crate::memory::addr::PhysAddr;
use crate::memory::table::{Caching, Flags};
use crate::memory::{self, Page, VirtAddr};

/// `IA32_APIC_BASE`. Carries the APIC's physical address, a hardware enable
/// bit, and the bit that says whether it is in x2APIC mode.
const IA32_APIC_BASE: u32 = 0x1b;
/// Bit 11: the hardware enable. Clearing it is not reversible without a reset
/// on several parts, so nothing here ever writes a zero to it.
const APIC_BASE_ENABLE: u64 = 1 << 11;
/// Bit 10: x2APIC mode, in which the MMIO window stops responding entirely.
const APIC_BASE_X2APIC: u64 = 1 << 10;

const ID: usize = 0x020;
const VERSION: usize = 0x030;
const TASK_PRIORITY: usize = 0x080;
const END_OF_INTERRUPT: usize = 0x0b0;
const SPURIOUS: usize = 0x0f0;
const IN_SERVICE: usize = 0x100;
const ERROR_STATUS: usize = 0x280;
const LVT_CMCI: usize = 0x2f0;
const LVT_TIMER: usize = 0x320;
const LVT_THERMAL: usize = 0x330;
const LVT_PERF: usize = 0x340;
const LVT_LINT0: usize = 0x350;
const LVT_LINT1: usize = 0x360;
const LVT_ERROR: usize = 0x370;
const TIMER_INITIAL_COUNT: usize = 0x380;
const TIMER_CURRENT_COUNT: usize = 0x390;
const TIMER_DIVIDE: usize = 0x3e0;

/// Bit 16 of an LVT entry: masked.
pub const LVT_MASKED: u32 = 1 << 16;
/// Bit 8 of the spurious register: a second enable, independent of the one in
/// `IA32_APIC_BASE`. Both are required.
const SPURIOUS_ENABLE: u32 = 1 << 8;

/// The vector a spurious interrupt is delivered on.
///
/// 0xff rather than anything tidier because on P6-family parts the low four
/// bits of this field are hardwired to one and writes to them are discarded --
/// ask for 0x20 there and you are given 0x2f. Choosing a vector whose low
/// nibble is already `f` means the question never comes up.
pub const SPURIOUS_VECTOR: u8 = 0xff;
/// Bit 17 of the timer LVT: periodic rather than one-shot.
const TIMER_PERIODIC: u32 = 1 << 17;

/// Where the timer lands. The first vector past the architectural exceptions.
pub const TIMER_VECTOR: u8 = 0x20;

/// Divide the bus clock by 16. The encoding is not a plain logarithm: the
/// meaningful bits are 3, 1 and 0, with bit 2 reserved in the middle.
const DIVIDE_BY_16: u32 = 0x3;
pub const DIVISOR: u32 = 16;

/// Where the APIC reports its own errors.
pub const ERROR_VECTOR: u8 = 0xfe;
/// The mapped address of the register window, or 0 before `init`.
///
/// An atomic rather than a lock because the tick handler writes an
/// end-of-interrupt through it on every interrupt. A lock here would be a lock
/// taken from a handler, which is the thing this whole phase is arranged to
/// avoid.
static BASE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug)]
pub enum Error {
    /// The firmware described no local APIC.
    NotDescribed,
    /// CPUID says this processor has none.
    Unsupported,
    /// The APIC is in x2APIC mode, where the MMIO window does not respond.
    /// Leaving that mode is a three-step dance through the disabled state and
    /// is not worth it for a kernel that can fall back to the PIT.
    X2Apic,
    /// The register window could not be made uncacheable.
    Mapping,
}

fn base() -> u64 {
    BASE.load(Ordering::Relaxed)
}

pub fn is_enabled() -> bool {
    base() != 0
}

/// # Safety
/// `offset` must be a real register and the APIC must be mapped.
unsafe fn read(offset: usize) -> u32 {
    unsafe { core::ptr::read_volatile((base() as usize + offset) as *const u32) }
}

/// # Safety
/// As [`read`], and the value must mean something for that register.
unsafe fn write(offset: usize, value: u32) {
    unsafe { core::ptr::write_volatile((base() as usize + offset) as *mut u32, value) };
}

/// Acknowledge the interrupt currently in service.
///
/// # Safety
/// Only from a handler for something the APIC actually delivered. An
/// end-of-interrupt with nothing in service is ignored; one issued for
/// something the APIC did *not* deliver clears an unrelated in-service bit
/// early, and the mismatch that follows leaves the highest one set forever --
/// at which point every interrupt at or below that priority stops arriving and
/// nothing says so.
pub unsafe fn end_of_interrupt() {
    unsafe { write(END_OF_INTERRUPT, 0) };
}

/// Bring the APIC up, or explain why not.
///
/// # Safety
/// Call once, with interrupts disabled, after `acpi::init` and after the heap.
pub unsafe fn init(address: Option<u64>) -> Result<(), Error> {
    if !cpu::has_apic() {
        return Err(Error::Unsupported);
    }
    let address = address.ok_or(Error::NotDescribed)?;

    let msr = unsafe { cpu::rdmsr(IA32_APIC_BASE) };
    if msr & APIC_BASE_X2APIC != 0 {
        return Err(Error::X2Apic);
    }

    // Uncacheable *before* the first access, not after. The other order leaves
    // write-back cache lines aliasing a device.
    let page = Page::containing(VirtAddr::from_phys(PhysAddr::new(address)));
    if unsafe { memory::protect(page, Flags::WRITABLE, Caching::Uncached) }.is_err() {
        return Err(Error::Mapping);
    }
    BASE.store(page.start().as_u64() + (address & 0xfff), Ordering::Relaxed);

    unsafe {
        // Hardware enable, then software enable, and only then anything else.
        //
        // The order is not cosmetic. While the APIC is software-disabled its
        // local-vector-table entries are not fully writable -- their mask bits
        // are held set -- and QEMU's model answers a write to one with the
        // "illegal register address" bit in the error status. Which is how the
        // order was found: the boot report printed `errors 0x00000080` and the
        // error register is the only thing that would ever have said so.
        cpu::wrmsr(IA32_APIC_BASE, msr | APIC_BASE_ENABLE);
        write(SPURIOUS, SPURIOUS_ENABLE | SPURIOUS_VECTOR as u32);

        // Accept every priority class. A nonzero task priority left behind by
        // firmware silently drops everything at or below it, and reads as a
        // timer that never fires.
        write(TASK_PRIORITY, 0);

        // Mask everything the firmware may have been using, and stop the timer,
        // before anything is allowed to arrive. LINT0 goes too: firmware leaves
        // it in ExtINT delivery so the 8259 can reach the CPU, and this is the
        // point at which the kernel has decided it will not be using the 8259.
        //
        // Only the entries this processor implements. Thermal monitoring
        // arrived with the Pentium 4 and the corrected-machine-check entry with
        // Nehalem; writing one that is not there is another illegal register
        // access.
        let entries = max_lvt();
        for lvt in [LVT_TIMER, LVT_LINT0, LVT_LINT1, LVT_PERF] {
            write(lvt, LVT_MASKED);
        }
        if entries >= 5 {
            write(LVT_THERMAL, LVT_MASKED);
        }
        if entries >= 6 {
            write(LVT_CMCI, LVT_MASKED);
        }
        write(TIMER_INITIAL_COUNT, 0);

        // Retire anything acknowledged but never completed. Each set bit in the
        // in-service registers pins the processor priority at its own class,
        // and one inherited bit is enough to mean the timer never arrives.
        for word in 0..8 {
            let mut bits = read(IN_SERVICE + word * 0x10);
            while bits != 0 {
                end_of_interrupt();
                bits &= bits - 1;
            }
        }

        // Last, so that errors are only reported once there is a vector to
        // report them on, and clear whatever the firmware left latched.
        write(LVT_ERROR, ERROR_VECTOR as u32);
        write(ERROR_STATUS, 0);
    }

    Ok(())
}

pub fn id() -> u32 {
    unsafe { read(ID) >> 24 }
}

pub fn version() -> u32 {
    unsafe { read(VERSION) & 0xff }
}

/// The highest local-vector-table entry this processor implements.
///
/// Bits 23:16 of the version register, and the field holds the count minus one.
/// Five means the six classic entries; six adds the corrected-machine-check
/// entry. Writing to one past what is implemented is an illegal register
/// access, which the APIC reports rather than ignores.
pub fn max_lvt() -> u32 {
    (unsafe { read(VERSION) } >> 16) & 0xff
}

/// Is anything still in service? Should be nothing, once the machine is idle.
///
/// The direct test for a missed end-of-interrupt, which is otherwise invisible:
/// the machine keeps running and one class of interrupt silently stops.
pub fn in_service() -> u32 {
    let mut set = 0;
    for word in 0..8 {
        set += unsafe { read(IN_SERVICE + word * 0x10) }.count_ones();
    }
    set
}

/// Read and clear the error status.
///
/// The register only latches into readable form on a write, which is why this
/// writes before reading rather than after.
pub fn errors() -> u32 {
    unsafe {
        write(ERROR_STATUS, 0);
        read(ERROR_STATUS)
    }
}

/// Start counting down from the largest value the timer takes, masked, so a
/// caller can measure how fast it runs.
///
/// # Safety
/// The APIC must be up.
pub unsafe fn start_measuring() {
    unsafe {
        // Divide configuration before the count. The other order latches a
        // count against whatever divisor was there before.
        write(TIMER_DIVIDE, DIVIDE_BY_16);
        write(LVT_TIMER, LVT_MASKED);
        write(TIMER_INITIAL_COUNT, u32::MAX);
    }
}

/// How far it has counted since [`start_measuring`].
pub fn measured() -> u32 {
    u32::MAX - unsafe { read(TIMER_CURRENT_COUNT) }
}

/// Deliver [`TIMER_VECTOR`] every `count` ticks of the divided bus clock.
///
/// # Safety
/// The APIC must be up and that vector must be handled -- including its
/// end-of-interrupt, without which exactly one interrupt is ever delivered.
pub unsafe fn start_periodic(count: u32) {
    unsafe {
        write(TIMER_DIVIDE, DIVIDE_BY_16);
        write(LVT_TIMER, TIMER_PERIODIC | TIMER_VECTOR as u32);
        write(TIMER_INITIAL_COUNT, count);
    }
}
