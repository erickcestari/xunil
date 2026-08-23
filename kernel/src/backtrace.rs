//! Walking the frame-pointer chain.
//!
//! The kernel is built with `-C force-frame-pointers=yes` (`.cargo/config.toml`),
//! so every frame stores the caller's `rbp` at `[rbp]` and the return address at
//! `[rbp + 8]`. Walking that is four lines; the rest of this file is refusing to
//! dereference anything that has not been proven safe first.
//!
//! That caution is the point. This code runs *after* something has already gone
//! wrong, quite possibly a smashed stack, and a backtrace that faults while
//! reporting a fault produces a double fault and no output at all.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::layout;
use crate::println;
use crate::sync::Global;

/// Deep enough to see how a fault was reached, shallow enough to stay readable
/// on a serial console.
const MAX_FRAMES: usize = 16;

/// The kernel stack plus the two IST stacks.
const MAX_STACKS: usize = 3;

#[derive(Clone, Copy)]
struct Range {
    low: u64,
    high: u64,
}

impl Range {
    const EMPTY: Self = Self { low: 0, high: 0 };

    fn contains(&self, address: u64) -> bool {
        self.low != self.high && address >= self.low && address < self.high
    }
}

static STACKS: Global<[Range; MAX_STACKS]> = Global::new([Range::EMPTY; MAX_STACKS]);

/// The stack the scheduler last switched onto.
///
/// A pair of atomics rather than a fourth entry in the table above, for two
/// reasons. The table is fixed and `register_stack` silently does nothing when
/// it is full, so registering every task stack means that past the fourth task
/// a fault prints `[ 0]` and stops -- in the phase whose bugs are stack bugs.
/// And `register_stack` says "only during single-threaded initialisation",
/// which a caller running on every context switch would make into a lie.
///
/// A backtrace only ever walks the stack it is standing on, so one moving range
/// is all that is ever needed. Read from the fault path, which must not take a
/// lock the faulting code might hold.
static CURRENT_LOW: AtomicU64 = AtomicU64::new(0);
static CURRENT_HIGH: AtomicU64 = AtomicU64::new(0);

/// Point the walker at the stack now in use.
///
/// Called by the scheduler on every switch, and once at boot for the stack the
/// bootloader supplied.
pub fn set_current_stack(low: u64, high: u64) {
    CURRENT_LOW.store(low, Ordering::Relaxed);
    CURRENT_HIGH.store(high, Ordering::Relaxed);
}

fn in_current_stack(address: u64) -> bool {
    let low = CURRENT_LOW.load(Ordering::Relaxed);
    let high = CURRENT_HIGH.load(Ordering::Relaxed);
    low != high && address >= low && address < high
}

/// Register a region that frame pointers are allowed to point into.
///
/// # Safety
/// Call only during single-threaded initialisation.
pub unsafe fn register_stack(low: u64, high: u64) {
    unsafe {
        let stacks = STACKS.get_mut();
        if let Some(slot) = stacks.iter_mut().find(|r| r.low == r.high) {
            *slot = Range { low, high };
        }
    }
}

fn in_a_stack(address: u64) -> bool {
    if in_current_stack(address) {
        return true;
    }
    let stacks = unsafe { &*STACKS.get() };
    stacks.iter().any(|range| range.contains(address))
}

/// Is this plausibly a return address into the kernel image?
fn in_kernel_text(address: u64) -> bool {
    let (start, end) = layout::kernel();
    (start.as_u64()..end.as_u64()).contains(&address)
}

/// Print a backtrace starting at a known instruction pointer and frame pointer.
pub fn print(rip: u64, rbp: u64) {
    println!("backtrace:");
    println!("  [ 0] {rip:#018x}");

    let mut frame = rbp;
    let mut depth = 1;

    while depth < MAX_FRAMES {
        // Stacks grow down, so each caller's frame sits at a higher address than
        // the callee's. A frame pointer that fails to move up is a corrupted
        // chain, and following it would loop forever.
        if !frame.is_multiple_of(8) || !in_a_stack(frame) || !in_a_stack(frame + 8) {
            break;
        }

        let next = unsafe { core::ptr::read_volatile(frame as *const u64) };
        let return_address = unsafe { core::ptr::read_volatile((frame + 8) as *const u64) };

        if !in_kernel_text(return_address) {
            break;
        }
        println!("  [{depth:2}] {return_address:#018x}");

        if next <= frame {
            break;
        }
        frame = next;
        depth += 1;
    }

    if depth == MAX_FRAMES {
        println!("  ... truncated at {MAX_FRAMES} frames");
    }
    println!("  resolve with: just sym <address>");
}

/// Print a backtrace of the caller.
#[inline(always)]
pub fn print_here() {
    let rip: u64;
    let rbp: u64;
    unsafe {
        core::arch::asm!(
            "lea {rip}, [rip]",
            "mov {rbp}, rbp",
            rip = out(reg) rip,
            rbp = out(reg) rbp,
            options(nomem, nostack, preserves_flags),
        );
    }
    print(rip, rbp);
}
