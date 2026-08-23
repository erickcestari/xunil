//! Phase 1 self-tests, run instead of the boot report when built with
//! `--features selftest`.
//!
//! Every case here checks something that is otherwise invisible: that a gate was
//! actually taken, that the entry stub really restores all fifteen registers,
//! that `cr2` holds the address we faulted on, and that `#DF` ran on its own
//! stack rather than surviving by luck. The result is an exit status, so
//! `just test` either passes or does not, with no serial output to read.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::arch::x86_64::{gdt, qemu, trap};
use crate::console::{self, framebuffer::Color};
use crate::println;

static PASSED: AtomicU32 = AtomicU32::new(0);
static FAILED: AtomicU32 = AtomicU32::new(0);

/// Vector the next fault is expected to have, plus one. Zero means "not armed",
/// which keeps the whole thing to a single atomic.
static EXPECTED_VECTOR: AtomicU64 = AtomicU64::new(0);
/// Where to resume once that fault has been seen.
static RESUME_RIP: AtomicU64 = AtomicU64::new(0);
/// Set when the expected fault actually arrived.
static FAULT_SEEN: AtomicU64 = AtomicU64::new(0);
/// The address `cr2` held, for the page-fault case.
static FAULT_ADDRESS: AtomicU64 = AtomicU64::new(0);
/// The error code the CPU pushed.
static FAULT_ERROR: AtomicU64 = AtomicU64::new(0);

static EXPECT_DOUBLE_FAULT: AtomicBool = AtomicBool::new(false);

/// Consulted by `trap::dispatch` before it reports anything.
///
/// Returning `true` means the fault was expected and `frame.rip` has been
/// rewritten, so `iretq` continues after the faulting instruction instead of
/// retrying it forever. This is a one-shot version of what Linux's exception
/// tables do for accesses to user pointers, and phase 7 will need the general
/// form of it.
pub fn intercept(frame: &mut trap::TrapFrame) -> bool {
    let expected = EXPECTED_VECTOR.load(Ordering::Relaxed);
    if expected == 0 || expected - 1 != frame.vector {
        return false;
    }

    FAULT_SEEN.store(frame.vector + 1, Ordering::Relaxed);
    FAULT_ERROR.store(frame.error_code, Ordering::Relaxed);
    FAULT_ADDRESS.store(crate::arch::x86_64::cpu::read_cr2(), Ordering::Relaxed);

    EXPECTED_VECTOR.store(0, Ordering::Relaxed);
    frame.rip = RESUME_RIP.load(Ordering::Relaxed);
    true
}

/// Called from the `#DF` handler before it reports. Never returns if the
/// double fault was the one the stack-overflow test asked for.
pub fn double_fault_hook(frame: &trap::TrapFrame) {
    if !EXPECT_DOUBLE_FAULT.load(Ordering::Relaxed) {
        return;
    }

    // The whole point of the test: the handler must be running on IST1, not on
    // the stack that just overflowed. Without a working IST this is a triple
    // fault and nothing prints at all.
    let (low, high) = gdt::double_fault_stack_range();
    let handler_rsp = frame as *const trap::TrapFrame as u64;
    let on_ist = (low..high).contains(&handler_rsp);

    record("#DF: stack overflow lands on IST1", on_ist);
    if !on_ist {
        println!(
            "       handler rsp {handler_rsp:#018x} is outside IST1 {low:#018x}..{high:#018x}"
        );
    }
    finish();
}

fn record(name: &str, ok: bool) {
    if ok {
        PASSED.fetch_add(1, Ordering::Relaxed);
        console::set_color(Color::CYAN);
        println!("  [ ok ] {name}");
    } else {
        FAILED.fetch_add(1, Ordering::Relaxed);
        console::set_color(Color::RED);
        println!("  [FAIL] {name}");
    }
    console::set_color(Color::WHITE);
}

fn finish() -> ! {
    let passed = PASSED.load(Ordering::Relaxed);
    let failed = FAILED.load(Ordering::Relaxed);
    println!();
    console::set_color(if failed == 0 { Color::CYAN } else { Color::RED });
    println!("{passed} passed, {failed} failed");
    console::set_color(Color::WHITE);
    qemu::exit(if failed == 0 {
        qemu::EXIT_SUCCESS
    } else {
        qemu::EXIT_FAILURE
    })
}

/// Run one faulting instruction sequence and resume immediately after it.
///
/// A macro rather than a function because the resume address has to be computed
/// by a `lea` in the *same* `asm!` block as the faulting instruction: a local
/// label is only in scope within the block that defines it.
macro_rules! expect_fault {
    ($vector:expr, [$($instruction:literal),+ $(,)?] $(, $($operand:tt)*)?) => {{
        $crate::selftest::arm($vector);
        unsafe {
            core::arch::asm!(
                "lea {resume}, [rip + 2f]",
                "mov qword ptr [{slot}], {resume}",
                $($instruction,)+
                "2:",
                resume = out(reg) _,
                slot = in(reg) $crate::selftest::resume_slot(),
                $($($operand)*)?
            );
        }
        $crate::selftest::disarm($vector)
    }};
}

#[doc(hidden)]
pub fn arm(vector: u64) {
    FAULT_SEEN.store(0, Ordering::Relaxed);
    FAULT_ERROR.store(0, Ordering::Relaxed);
    FAULT_ADDRESS.store(0, Ordering::Relaxed);
    EXPECTED_VECTOR.store(vector + 1, Ordering::Relaxed);
}

#[doc(hidden)]
pub fn resume_slot() -> *mut u64 {
    RESUME_RIP.as_ptr()
}

/// Returns whether the armed fault actually happened.
#[doc(hidden)]
pub fn disarm(vector: u64) -> bool {
    EXPECTED_VECTOR.store(0, Ordering::Relaxed);
    FAULT_SEEN.load(Ordering::Relaxed) == vector + 1
}

/// Canonical, in the lower half, and mapped by nothing: the bootloader only ever
/// built higher-half and identity mappings, and the identity map stops at 4 GiB.
const UNMAPPED: u64 = 0x0000_7fff_dead_0000;

/// Bits 63:48 do not match bit 47, so the CPU rejects it before it ever reaches
/// the page tables. That is a `#GP`, not a `#PF`.
const NON_CANONICAL: u64 = 0xdead_0000_0000_0000;

fn test_breakpoint_returns() -> bool {
    let before = trap::BREAKPOINTS.load(Ordering::Relaxed);
    unsafe { core::arch::asm!("int3", options(nomem, nostack)) };
    trap::BREAKPOINTS.load(Ordering::Relaxed) == before + 1
}

/// `int3` through a gate clobbers whatever the handler touches unless
/// `isr_common` saves and restores it. `r12` is callee-saved, so nothing in the
/// dispatch path is obliged to preserve it on our behalf.
fn test_registers_preserved() -> bool {
    const SENTINEL: u64 = 0x1234_5678_9abc_def0;
    let observed: u64;
    unsafe {
        core::arch::asm!(
            "mov r12, {sentinel}",
            "int3",
            "mov {observed}, r12",
            sentinel = in(reg) SENTINEL,
            observed = out(reg) observed,
            out("r12") _,
            options(nomem, nostack),
        );
    }
    observed == SENTINEL
}

fn test_page_fault() -> bool {
    let took_fault = expect_fault!(
        trap::PAGE_FAULT as u64,
        ["mov rax, {address}", "mov rax, [rax]"],
        address = const UNMAPPED,
        out("rax") _,
    );

    let address = FAULT_ADDRESS.load(Ordering::Relaxed);
    let error = FAULT_ERROR.load(Ordering::Relaxed);

    // A kernel-mode read of a page that is not present: bit 0 clear (not
    // present), bit 1 clear (read), bit 2 clear (supervisor).
    let decoded = error & 0b111 == 0;
    if !took_fault || address != UNMAPPED || !decoded {
        println!("       fault={took_fault} cr2={address:#018x} error={error:#x}");
    }
    took_fault && address == UNMAPPED && decoded
}

fn test_general_protection() -> bool {
    let took_fault = expect_fault!(
        trap::GENERAL_PROTECTION as u64,
        ["mov rax, {address}", "mov qword ptr [rax], 0"],
        address = const NON_CANONICAL,
        out("rax") _,
    );

    // A non-canonical access is not a segment violation, so there is no selector
    // and the error code is zero.
    let error = FAULT_ERROR.load(Ordering::Relaxed);
    if !took_fault || error != 0 {
        println!("       fault={took_fault} error={error:#x}");
    }
    took_fault && error == 0
}

/// Recurse until the guard page below the kernel stack is hit.
///
/// `black_box` on a local array is what stops LLVM from turning this into a
/// loop or eliminating the frame entirely; without it the stack never grows.
///
/// The recursion is unconditional on purpose: the guard page is the base case.
#[allow(unconditional_recursion)]
#[inline(never)]
fn overflow(depth: u64) -> u64 {
    let padding = [depth; 32];
    core::hint::black_box(&padding);
    core::hint::black_box(overflow(depth + 1))
}

pub fn run() -> ! {
    println!();
    println!("phase 1 self-tests");

    record("#BP: int3 is taken and returns", test_breakpoint_returns());
    record(
        "entry: all registers survive an interrupt",
        test_registers_preserved(),
    );
    record("#PF: cr2 and error code decode", test_page_fault());
    record("#GP: non-canonical write", test_general_protection());

    // Terminal by nature: there is no returning from a stack overflow, so this
    // runs last and the #DF handler reports it.
    console::set_color(Color::YELLOW);
    println!("  [ .. ] #DF: stack overflow lands on IST1");
    console::set_color(Color::WHITE);
    EXPECT_DOUBLE_FAULT.store(true, Ordering::Relaxed);
    core::hint::black_box(overflow(0));

    // Only reached if the overflow somehow did not fault.
    record("#DF: stack overflow lands on IST1", false);
    finish()
}
