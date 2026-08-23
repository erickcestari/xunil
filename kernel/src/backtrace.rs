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

use crate::println;
use crate::sync::Global;

// Emitted by `kernel/linker.ld` around the loaded image.
unsafe extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

/// Deep enough to see how a fault was reached, shallow enough to stay readable
/// on a serial console.
const MAX_FRAMES: usize = 16;

/// The kernel stack plus the two IST stacks.
const MAX_STACKS: usize = 4;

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
    let stacks = unsafe { &*STACKS.get() };
    stacks.iter().any(|range| range.contains(address))
}

/// Is this plausibly a return address into the kernel image?
fn in_kernel_text(address: u64) -> bool {
    let start = &raw const __kernel_start as u64;
    let end = &raw const __kernel_end as u64;
    (start..end).contains(&address)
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
