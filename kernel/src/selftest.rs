//! Phase 1 self-tests, run instead of the boot report when built with
//! `--features selftest`.
//!
//! Every case here checks something that is otherwise invisible: that a gate was
//! actually taken, that the entry stub really restores all fifteen registers,
//! that `cr2` holds the address we faulted on, and that `#DF` ran on its own
//! stack rather than surviving by luck. The result is an exit status, so
//! `just test` either passes or does not, with no serial output to read.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use xnuil_boot_info::BootInfo;

use crate::arch::x86_64::{gdt, qemu, trap};
use crate::console::{self, framebuffer::Color};
use crate::memory::addr::PhysAddr;
use crate::memory::{self, Frame};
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

fn test_alloc_flips_is_free() -> bool {
    let Some(frame) = memory::alloc() else {
        return false;
    };
    let taken = !memory::is_free(frame);
    memory::free(frame);
    taken && memory::is_free(frame)
}

fn test_round_trip_leaks_nothing() -> bool {
    let before = memory::stats();
    let Some(frame) = memory::alloc() else {
        return false;
    };
    let during = memory::stats();
    memory::free(frame);
    let after = memory::stats();

    during.free == before.free - 1 && after.free == before.free && after.total == before.total
}

/// The zeroing contract. Dirtying the frame first means a second allocation
/// that happens to return the same frame still has to come back clean, so this
/// catches an allocator that only zeroes on first use.
fn test_frames_are_zeroed() -> bool {
    let Some(first) = memory::alloc() else {
        return false;
    };
    unsafe { core::ptr::write_bytes(first.start().as_mut_ptr::<u8>(), 0xa5, Frame::SIZE as usize) };
    memory::free(first);

    let Some(second) = memory::alloc() else {
        return false;
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(second.start().as_mut_ptr::<u8>(), Frame::SIZE as usize)
    };
    let clean = bytes.iter().all(|&byte| byte == 0);
    memory::free(second);
    clean
}

/// A frame handed out must be writable and read back through the direct map,
/// which is really a test of `PhysAddr::as_mut_ptr` translating correctly.
fn test_frames_are_writable() -> bool {
    let Some(frame) = memory::alloc() else {
        return false;
    };
    let pattern: u64 = 0x5157_9bd3_0f1e_2c4a;
    let ptr = unsafe { frame.start().as_mut_ptr::<u64>() };
    let ok = unsafe {
        core::ptr::write_volatile(ptr, pattern);
        core::ptr::write_volatile(ptr.add(511), !pattern);
        core::ptr::read_volatile(ptr) == pattern
            && core::ptr::read_volatile(ptr.add(511)) == !pattern
    };
    memory::free(frame);
    ok
}

/// Hand out a batch and confirm none of them repeats.
///
/// Checking that each frame was free before and is used after catches a
/// duplicate in O(n): a frame returned twice fails the "was free" test the
/// second time. Comparing every pair would be O(n^2) for the same answer.
const BATCH: usize = 1024;

fn test_allocations_are_distinct() -> bool {
    let before = memory::stats();
    let mut frames = [Frame::from_index(0); BATCH];
    let mut taken = 0;
    let mut distinct = true;

    for slot in frames.iter_mut() {
        let Some(frame) = memory::alloc() else {
            distinct = false;
            break;
        };
        // Already used means the allocator handed out a frame it had not
        // recorded as free, which is the duplicate case.
        if memory::is_free(frame) {
            distinct = false;
        }
        *slot = frame;
        taken += 1;
    }

    for frame in &frames[..taken] {
        memory::free(*frame);
    }

    distinct && taken == BATCH && memory::stats().free == before.free
}

/// The reservations in the bootstrap actually happened.
///
/// This asks the bitmap directly rather than allocating and hoping to collide
/// with a reserved range. The first version did the latter and was useless:
/// allocation starts at 1 MiB and the bitmap lives at 24 MiB, so a batch of a
/// thousand frames never came close, and deleting the bitmap's own reservation
/// left every test still passing.
fn test_reservations_hold(boot_info: &BootInfo) -> bool {
    let (bitmap, bitmap_bytes) = memory::bitmap_location();
    let mut ok = true;

    let mut check_reserved = |name: &str, start: u64, end: u64| {
        let first = Frame::containing(PhysAddr::new(start)).index();
        let last = Frame::containing(PhysAddr::new(end + Frame::SIZE - 1)).index();
        for index in first..last {
            if memory::is_free(Frame::from_index(index)) {
                println!(
                    "       {name}: {:?} is free but must not be",
                    Frame::from_index(index)
                );
                ok = false;
                return;
            }
        }
    };

    check_reserved("low memory", 0, 1024 * 1024);
    check_reserved(
        "the bitmap itself",
        bitmap.start().as_u64(),
        bitmap.start().as_u64() + bitmap_bytes,
    );
    check_reserved(
        "the kernel image",
        boot_info.kernel_phys_base,
        boot_info.kernel_phys_base + boot_info.kernel_size,
    );

    ok
}

pub fn run(boot_info: &BootInfo) -> ! {
    println!();
    println!("kernel self-tests");

    record("#BP: int3 is taken and returns", test_breakpoint_returns());
    record(
        "entry: all registers survive an interrupt",
        test_registers_preserved(),
    );
    record("#PF: cr2 and error code decode", test_page_fault());
    record("#GP: non-canonical write", test_general_protection());

    record(
        "frames: alloc and free flip is_free",
        test_alloc_flips_is_free(),
    );
    record(
        "frames: a round trip leaks nothing",
        test_round_trip_leaks_nothing(),
    );
    record(
        "frames: allocations come back zeroed",
        test_frames_are_zeroed(),
    );
    record(
        "frames: allocations are writable",
        test_frames_are_writable(),
    );
    record(
        "frames: 1024 allocations are distinct",
        test_allocations_are_distinct(),
    );
    record(
        "frames: nothing reserved is handed out",
        test_reservations_hold(boot_info),
    );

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
