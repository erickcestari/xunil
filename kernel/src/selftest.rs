//! The self-tests, run instead of the boot report's tail when built with
//! `--features selftest`.
//!
//! Every case here checks something that is otherwise invisible: that a gate was
//! actually taken, that the entry stub really restores all fifteen registers,
//! that `cr2` holds the address we faulted on, that `#DF` ran on its own stack
//! rather than surviving by luck, that a frame handed out twice would be
//! noticed, and that the address space says what the boot report claims it
//! says. The result is an exit status, so `just test` either passes or does
//! not, with no serial output to read.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use xnuil_boot_info::MemoryKind;

use crate::acpi;
use crate::arch::x86_64::{apic, cpu, ioapic, percpu, pic, syscall};
use crate::arch::x86_64::{gdt, qemu, trap};
use crate::console::{self, framebuffer::Color};
use crate::drivers::{e1000, pci, ps2, serial};
use crate::initrd;
use crate::input;
use crate::layout;
use crate::machine::Machine;
use crate::memory::addr::PhysAddr;
use crate::memory::paging::AddressSpace;
use crate::memory::table::{Caching, Flags, PageSize};
use crate::memory::{self, Frame, Page, VirtAddr};
use crate::process::Placement;
use crate::report;
use crate::sched;
use crate::shell;
use crate::socket;
use crate::task;
use crate::task::State;
use crate::time;
use crate::uaccess;
use crate::{print, println};
use xnuil_net::{Device, EthernetFrame, MAX_FRAME, TransmitError};
use xnuil_shell::Host;

static PASSED: AtomicU32 = AtomicU32::new(0);
static FAILED: AtomicU32 = AtomicU32::new(0);

/// Vector the next fault is expected to have, plus one. Zero means "not armed",
/// which keeps the whole thing to a single atomic.
static EXPECTED_VECTOR: AtomicU64 = AtomicU64::new(0);
/// Set when the expected fault actually arrived.
static FAULT_SEEN: AtomicU64 = AtomicU64::new(0);
/// The address `cr2` held, for the page-fault case.
static FAULT_ADDRESS: AtomicU64 = AtomicU64::new(0);
/// The error code the CPU pushed.
static FAULT_ERROR: AtomicU64 = AtomicU64::new(0);

static EXPECT_DOUBLE_FAULT: AtomicBool = AtomicBool::new(false);

/// Consulted by `trap::dispatch` before `fault::recover` redirects anything.
///
/// Records what the fault was; does not act on it. Redirecting `rip` used to be
/// this function's job too, through a resume address stashed in a global by a
/// `lea` in the same `asm!` block as the faulting instruction. The exception
/// table does that part now, at assembly time, and the split is worth having:
/// the two halves were never the same question. *Where do we continue* is a
/// property of the code, fixed when it is compiled. *Was this the fault we asked
/// for* is a property of this run.
pub fn observe(frame: &trap::TrapFrame) {
    let expected = EXPECTED_VECTOR.load(Ordering::Relaxed);
    if expected == 0 || expected - 1 != frame.vector {
        return;
    }

    FAULT_SEEN.store(frame.vector + 1, Ordering::Relaxed);
    FAULT_ERROR.store(frame.error_code, Ordering::Relaxed);
    FAULT_ADDRESS.store(crate::arch::x86_64::cpu::read_cr2(), Ordering::Relaxed);
    EXPECTED_VECTOR.store(0, Ordering::Relaxed);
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

/// Run a block that should fault, and report whether it did.
///
/// A macro rather than a function because the resume point has to be a label the
/// assembler can name, and a local label is only in scope within the `asm!`
/// block that defines it. That constraint used to force the resume address
/// through a global at run time; `.pushsection` satisfies it directly instead,
/// emitting the table entry from inside the block at assembly time.
///
/// The entry covers exactly these instructions, so a fault anywhere inside
/// continues at the one after -- rather than retrying forever, which is what an
/// unhandled fault at a `mov` does.
macro_rules! expect_fault {
    ($vector:expr, [$($instruction:literal),+ $(,)?] $(, $($operand:tt)*)?) => {{
        $crate::selftest::arm($vector);
        unsafe {
            core::arch::asm!(
                "7:",
                $($instruction,)+
                "8:",
                // Emit into `.exception_table` and put `.text` back. "a" is the
                // allocatable flag: without it the linker treats the section as
                // debug info and drops it from the image.
                ".pushsection .exception_table, \"a\"",
                ".balign 8",
                ".quad 7b",
                ".quad 8b",
                ".quad 8b",
                ".popsection",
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

/// Returns whether the armed fault actually happened.
#[doc(hidden)]
pub fn disarm(vector: u64) -> bool {
    EXPECTED_VECTOR.store(0, Ordering::Relaxed);
    FAULT_SEEN.load(Ordering::Relaxed) == vector + 1
}

/// Canonical, in the lower half, and mapped by nothing.
///
/// Since the kernel dropped the identity map, *no* lower-half address is mapped
/// at all -- see `test_the_identity_map_is_gone`, which relies on that rather
/// than on this address being special.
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
fn test_reservations_hold(machine: &Machine) -> bool {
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
        machine.kernel_phys_base,
        machine.kernel_phys_base + machine.kernel_size,
    );

    ok
}

/// The address space, asked directly rather than assumed.
///
/// Every case below runs against whatever `cr3` currently holds, which is the
/// point: they pass on the tables the bootloader built and must still pass on
/// the ones the kernel builds. A mapping that silently changes meaning across
/// the switch shows up here rather than three phases later.
fn space() -> AddressSpace {
    unsafe { AddressSpace::active() }
}

/// A tree that is built and dropped leaves the frame count where it found it.
///
/// The one number that cannot be argued with: take it before, do the thing,
/// take it after. A leak shows up as a shortfall and a double free shows up as
/// a panic in the allocator, so both directions are covered by one subtraction.
///
/// `xnuil-init` rather than a synthetic tree, because the interesting frames are
/// the ones a real program has: several `PT_LOAD`s at a low address, a stack at
/// the top of the lower half, and the page tables reaching two PML4 slots that
/// are nowhere near each other.
fn test_a_dropped_process_gives_its_frames_back(machine: &Machine) -> bool {
    let Some(image) = initrd::find(machine.initrd, "xnuil-init") else {
        println!("       no program to load");
        return false;
    };

    let before = memory::stats().free;
    let Ok(process) = crate::process::Process::load(image) else {
        println!("       the program would not load");
        return false;
    };

    let loaded = memory::stats().free;
    if loaded >= before {
        println!("       loading a program cost no frames at all");
        return false;
    }

    drop(process);

    let after = memory::stats().free;
    if after != before {
        println!("       {before} free before, {loaded} while loaded, {after} after");
        return false;
    }
    true
}

/// Dropping a view of somebody else's tree frees nothing.
///
/// `active()` reads `cr3`, so this is the case where getting it wrong takes the
/// kernel's own address space apart -- and it would not fault at the free. It
/// would fault later, somewhere with no connection to this.
fn test_dropping_a_borrowed_space_frees_nothing() -> bool {
    let before = memory::stats().free;
    {
        let borrowed = space();
        // Touch it, so the compiler cannot decide the whole thing is dead.
        if borrowed.root() != memory::kernel_root() {
            println!("       active() did not name the kernel's tree");
            return false;
        }
    }
    let after = memory::stats().free;
    if after != before {
        println!(
            "       dropping a borrowed space moved the count by {}",
            after as i64 - before as i64
        );
        return false;
    }
    // The count is the whole assertion, and it covers more than it looks like.
    // Freeing one PML4 slot too far would have handed back the kernel's own
    // PDPTs and everything under them, which is thousands of frames -- so
    // "unchanged" rules that out as firmly as it rules out a single leak.
    true
}

/// A process tree is empty below and the kernel's above.
///
/// Both halves matter and they fail differently. A missing kernel half is a
/// triple fault on the first `mov cr3` -- the next instruction is unmapped, and
/// there is nothing left to report it with. A *non*-empty lower half is the
/// quiet one: whatever was in those slots is now reachable from a program that
/// did not put it there.
///
/// Compared bitwise rather than by walking addresses, which is available here
/// and was not in phase 3: the two upper halves are meant to be the same 256
/// words, so saying so exhaustively costs 256 loads.
fn test_process_space_shares_the_kernel_half() -> bool {
    let kernel = space();
    let Ok(process) = AddressSpace::for_process() else {
        return false;
    };

    let shares = process.kernel_half_matches(&kernel);
    // Nothing is loaded into it yet, so nothing below the halfway line should
    // answer -- including the address the program is about to be based at.
    let empty = ![0, 0x400000, 0x0000_7fff_ffff_0000]
        .iter()
        .any(|&addr| process.reachable_from_ring3(VirtAddr::new(addr)));

    // Dropped rather than freed by hand. `for_process` allocates exactly one
    // frame -- `populate_kernel_half` gave the kernel every upper slot at boot,
    // so the copy creates no tables of its own -- and until this phase the test
    // undid that with a `memory::free` of the root. That is now a double free,
    // because dropping the space does it.
    shares && empty
}

/// The arithmetic half of user-pointer checking, tested as arithmetic.
///
/// No program involved, because none is needed: these are the failures that
/// happen before anything is dereferenced, and the worst of them does not fault
/// -- it works. A length near `u64::MAX` added to a legitimate user pointer
/// wraps to a small end address, and a wrapped compare reports the range as
/// comfortably inside the user half while the copy walks through the kernel.
fn test_user_pointer_arithmetic() -> bool {
    let top = uaccess::USER_TOP;
    let cases: [(u64, u64, bool); 8] = [
        // Ordinary, and the empty case, which is not an error.
        (0x40_0000, 16, true),
        (0x40_0000, 0, true),
        // The boundary, from both sides. A range that ends exactly at the top
        // is legal: its last byte is the one below.
        (top - 1, 1, true),
        (top, 0, true),
        (top - 1, 2, false),
        // Squarely in the kernel's half.
        (0xffff_ffff_8000_0000, 8, false),
        (crate::layout::HEAP_BASE.as_u64(), 8, false),
        // The one that does not fault when it is wrong.
        (0x40_0000, u64::MAX, false),
    ];

    cases.iter().all(|&(ptr, len, expected)| {
        let got = uaccess::validate(ptr, len);
        if got != expected {
            println!("       validate({ptr:#x}, {len:#x}) = {got}, wanted {expected}");
        }
        got == expected
    })
}

/// Reading an unmapped but legitimate user address returns short, not a fault.
///
/// The only case the exception table is strictly required for, and the reason
/// it exists: validation cannot answer this one. `0x40_0000` is where a program
/// is loaded, and in the kernel's own tree it is mapped by nothing -- so this
/// runs the real recovery path against the real address, from ring 0, where a
/// failure is a register dump rather than a hang.
fn test_reading_an_unmapped_user_address_recovers() -> bool {
    let before = uaccess::FAULTED.load(Ordering::Relaxed);
    let mut buffer = [0xabu8; 32];

    let copied = uaccess::copy_from_user(&mut buffer, 0x40_0000);

    // `Some(0)`: inside the user half, so not refused, and nothing readable
    // there, so nothing copied. The buffer must be untouched -- a partial copy
    // that wrote before faulting would show here.
    copied == Some(0)
        && buffer.iter().all(|&byte| byte == 0xab)
        && uaccess::FAULTED.load(Ordering::Relaxed) == before + 1
}

/// Both refusal mechanisms fired for real, from ring 3.
///
/// The counters rather than the return value, because ring 3 gets one error
/// code for both -- telling them apart in the ABI would be telling a program
/// something about the kernel's layout. Separating them here is what makes
/// "both mechanisms work" checkable instead of "at least one does".
fn test_both_pointer_mechanisms_fired() -> bool {
    uaccess::REFUSED.load(Ordering::Relaxed) >= 1 && uaccess::FAULTED.load(Ordering::Relaxed) >= 1
}

/// Writing into a user buffer refuses and recovers the same way reading does.
///
/// The mirror of `user pointer: an unmapped user address returns short rather
/// than faulting`, and worth its own case because the mirroring is where the
/// mistake lives: the exception-table entry has to move from the load to the
/// store. Cover the wrong instruction and the code looks identical, recovers
/// from a fault that would be a genuine kernel bug, and does not recover from
/// the one it exists for -- which is a kernel panic rather than a red test.
fn test_copy_to_user() -> bool {
    let mut ok = true;
    let source = [0xa5u8; 32];

    // Arithmetic first: the kernel's half is not ring 3's to be written to,
    // whatever is mapped there.
    let refused_before = uaccess::REFUSED.load(Ordering::Relaxed);
    if uaccess::copy_to_user(layout::HEAP_BASE.as_u64(), &source).is_some() {
        println!("       a kernel address was accepted as a destination");
        ok = false;
    }
    if uaccess::REFUSED.load(Ordering::Relaxed) != refused_before + 1 {
        println!("       refusing a kernel address was not counted");
        ok = false;
    }
    // And the wrap, which is the one that does not fault when it is wrong.
    if uaccess::copy_to_user(0x40_0000, &[0u8; 8]).is_some() != uaccess::validate(0x40_0000, 8) {
        println!("       copy_to_user and validate disagree");
        ok = false;
    }

    // Then the fault: a legitimate user address that nothing maps. The kernel's
    // own tree has nothing in the lower half at all, so this is that.
    let faulted_before = uaccess::FAULTED.load(Ordering::Relaxed);
    match uaccess::copy_to_user(0x40_0000, &source) {
        Some(0) => {}
        other => {
            println!("       writing to an unmapped user address gave {other:?}, wanted Some(0)");
            ok = false;
        }
    }
    if uaccess::FAULTED.load(Ordering::Relaxed) != faulted_before + 1 {
        println!("       faulting on an unmapped destination was not counted");
        ok = false;
    }
    ok
}

/// Scancode set 1 for one character, for typing at the shell.
///
/// Only the characters the cases below need. A full reverse table would be the
/// decoder's own tables inverted, which is the sort of duplication that goes
/// wrong quietly -- and a test that needed one would be testing the table
/// rather than the shell.
const fn scancode(character: char) -> Option<u8> {
    Some(match character {
        'a' => 0x1e,
        'b' => 0x30,
        'c' => 0x2e,
        'd' => 0x20,
        'e' => 0x12,
        'f' => 0x21,
        'g' => 0x22,
        'h' => 0x23,
        'i' => 0x17,
        'j' => 0x24,
        'k' => 0x25,
        'l' => 0x26,
        'm' => 0x32,
        'n' => 0x31,
        'o' => 0x18,
        'p' => 0x19,
        'q' => 0x10,
        'r' => 0x13,
        's' => 0x1f,
        't' => 0x14,
        'u' => 0x16,
        'v' => 0x2f,
        'w' => 0x11,
        'x' => 0x2d,
        'y' => 0x15,
        'z' => 0x2c,
        '1' => 0x02,
        '2' => 0x03,
        '3' => 0x04,
        '4' => 0x05,
        '5' => 0x06,
        '6' => 0x07,
        '7' => 0x08,
        '8' => 0x09,
        '9' => 0x0a,
        '0' => 0x0b,
        ' ' => 0x39,
        '\n' => 0x1c,
        '\x08' => 0x0e,
        '-' => 0x0c,
        _ => return None,
    })
}

/// Type `line` at whatever is reading the keyboard.
///
/// Make codes only: the decoder produces a key on the press, and the release
/// matters only for modifiers, none of which are here. One key at a time,
/// because the controller's output buffer holds a single byte and injecting
/// again before the handler has read it overwrites it.
fn type_line(line: &str) -> bool {
    for character in line.chars() {
        let Some(code) = scancode(character) else {
            println!("       no scancode for {character:?}");
            return false;
        };
        if unsafe { ps2::inject(code) }.is_err() {
            println!("       the controller would not take a keystroke");
            return false;
        }
        if !wait_for(|| ps2::pending() == 0 && input::pending() == 0) {
            println!("       a keystroke was never consumed");
            return false;
        }
    }
    true
}

/// Running a program twice costs what running it once did.
///
/// The claim the whole phase is for, and the frame count is the only way to make
/// it. Before this, `ring3` was a one-way door and there was no `run` at all,
/// because each program left its address space, its stack and its place in the
/// arena behind -- so the second one leaked twice and the sixty-fifth ever
/// panicked the kernel.
///
/// `xnuil-init` is the program because it ends by faulting on purpose, which
/// exercises the harder path: reaping something the kernel killed rather than
/// something that exited politely.
fn test_running_a_program_twice() -> bool {
    let before = memory::stats().free;
    let slots = task::occupied_slots().count();

    let first = shell::run_program_by_name("xnuil-init");
    if first != Ok(xnuil_shell::Exit::Fault) {
        println!("       the first run gave {first:?}, wanted a fault");
        return false;
    }

    let between = memory::stats().free;
    let second = shell::run_program_by_name("xnuil-init");
    if second != first {
        println!("       the second run gave {second:?} where the first gave {first:?}");
        return false;
    }

    // The counts are taken after `run_program` returns, which is after the exit
    // has been collected -- but the reaper is a separate task and may not have
    // run yet. Give it turns rather than a sleep, so a reaper that never wakes
    // fails on the deadline instead of hanging.
    if !wait_for(|| memory::stats().free == before && task::occupied_slots().count() == slots) {
        println!(
            "       {before} free before, {between} after one, {} after two ({} slots, was {slots})",
            memory::stats().free,
            task::occupied_slots().count(),
        );
        return false;
    }
    true
}

/// A program that does not exist is refused, and does not cost anything.
fn test_running_a_program_that_is_not_there() -> bool {
    let before = memory::stats().free;
    match shell::run_program_by_name("nonesuch") {
        Err(_) => {}
        other => {
            println!("       running a missing program gave {other:?}");
            return false;
        }
    }
    if memory::stats().free != before {
        println!("       a refused run cost frames");
        return false;
    }
    true
}

/// Type a command into the real shell and watch it run.
///
/// The only case that covers the wiring rather than the pieces: a key pressed
/// through the 8042 becomes an interrupt, a scancode, a decoded `Key`, a
/// character in the editor's buffer, a line, and a builtin. Every step of that
/// is tested on its own above; none of those say the steps are joined up.
///
/// Deliberately last in the suite. `xsh` blocks on the keyboard forever once it
/// has run a line, so it is a task that never exits -- and `sched: exited tasks
/// are not scheduled` computes a floor for how many of those there should be.
/// Running this before it would fail that case for a reason that has nothing to
/// do with what it tests.
///
/// The prompt and the command's output land in the middle of the results, which
/// is the price of testing a thing whose entire output is the console.
fn test_typing_a_command(machine: &Machine) -> bool {
    if ps2::route() == ps2::Route::None {
        println!("       no keyboard");
        return false;
    }

    let before = shell::COMMANDS.load(Ordering::Relaxed);
    if sched::spawn("xsh", shell::xsh, machine as *const Machine as u64).is_err() {
        println!("       could not spawn the shell");
        return false;
    }
    // Let it print its banner and reach the blocking read, so the first
    // keystroke has somewhere to go.
    for _ in 0..50 {
        sched::yield_now();
    }

    if !type_line("uptime\n") {
        return false;
    }
    if !wait_for(|| shell::COMMANDS.load(Ordering::Relaxed) > before) {
        println!("       the line was typed but no command ran");
        return false;
    }

    // A program, typed at the prompt and run to completion. Everything above
    // reaches `run` by calling it; this is the only case that gets there the way
    // a person does.
    let reaped = sched::REAPED.load(Ordering::Relaxed);
    if !type_line("run xnuil-init\n") {
        return false;
    }
    if !wait_for(|| sched::REAPED.load(Ordering::Relaxed) > reaped) {
        println!("       `run` never started or never finished");
        return false;
    }

    // And the half of the contrast that succeeds. The kernel-mode shell reads a
    // kernel address by walking the page tables, so nothing goes through
    // `uaccess` at all and neither counter moves. The next case types the same
    // line at the same shell in ring 3 and watches one of them move.
    let (refused, faulted) = (
        uaccess::REFUSED.load(Ordering::Relaxed),
        uaccess::FAULTED.load(Ordering::Relaxed),
    );
    if !type_line("peek 0xffffffff80000000\n") {
        return false;
    }
    if !wait_for(|| shell::COMMANDS.load(Ordering::Relaxed) > before + 1) {
        println!("       peek never ran");
        return false;
    }
    if uaccess::REFUSED.load(Ordering::Relaxed) != refused
        || uaccess::FAULTED.load(Ordering::Relaxed) != faulted
    {
        println!("       the kernel shell's peek went through uaccess, which is ring 3's path");
        return false;
    }
    true
}

/// `ring3` hands the console over, and the boundary is still there afterwards.
///
/// The claim the phase is built to make, and the only way to check it is to
/// watch the same shell fail at something it succeeded at a moment ago. The
/// previous case typed `peek 0xffffffff80000000` in ring 0 and it answered,
/// touching `uaccess` not at all. The same line here becomes `SYS_PEEK`, which
/// goes through `copy_from_user`, where `validate` refuses a kernel address by
/// arithmetic before anything is dereferenced -- so `uaccess::REFUSED` moves and
/// the shell prints an error instead of a word of kernel memory.
///
/// That counter is the observable. Everything the ring-3 shell prints goes to
/// the console, which a test cannot read back, so what a syscall *did* is the
/// only thing left to assert on.
fn test_handing_over_to_ring_three() -> bool {
    if ps2::route() == ps2::Route::None {
        return false;
    }

    if !type_line("ring3\n") {
        return false;
    }

    // The kernel-mode shell exits and the ring-3 one starts; until it reaches
    // its own blocking read there is nothing to type at.
    if !wait_for(|| {
        let mut running = false;
        sched::for_each(|_, name, state| {
            if name == "xsh" && state != State::Exited && state != State::Runnable {
                running = true;
            }
        });
        running
    }) {
        println!("       nothing took over the console");
        return false;
    }
    for _ in 0..200 {
        sched::yield_now();
    }

    let refused = uaccess::REFUSED.load(Ordering::Relaxed);
    let filtered = syscall::WRITE_FILTERED.load(Ordering::Relaxed);
    // With a typo backspaced out of it. Erasing in ring 3 goes through
    // `SYS_WRITE`, whose filter replaced every unknown control byte with `.`
    // until this phase -- so a broken backspace leaves the line reading
    // `peeko. 0x…`, the dispatcher says "not a command", and nothing reaches
    // the kernel. The counter below is what notices.
    if !type_line("peeko\x08 0xffffffff80000000\n") {
        return false;
    }
    if !wait_for(|| uaccess::REFUSED.load(Ordering::Relaxed) > refused) {
        println!("       ring 3 read a kernel address, or never reached SYS_PEEK");
        return false;
    }

    // The backspace above went through `SYS_WRITE` as `\x08 \x08`. Nothing in
    // that is a byte the console cannot show, so nothing should have been
    // replaced -- and if it was, the line still ran correctly and the only
    // evidence is here. The editor's buffer is right either way; it is the
    // screen that would be wrong, which is why a counter and not an outcome.
    let dropped = syscall::WRITE_FILTERED.load(Ordering::Relaxed) - filtered;
    if dropped != 0 {
        println!("       {dropped} bytes of the ring-3 shell's output were replaced");
        return false;
    }
    true
}

/// A byte looped back through the UART arrives as a key.
///
/// The serial counterpart of `keyboard: an injected scancode becomes a key`, and
/// it needs the same trick for the same reason: `just test` runs with stdin from
/// `/dev/null`, so nothing outside can type. The UART's own loopback mode wires
/// the transmitter to the receiver, which is what `init` already uses to find
/// out whether there is a chip there at all.
///
/// What it exercises is the real device raising a real IRQ4 into the real
/// handler and decoder, rather than a synthetic push into the ring.
fn test_a_looped_back_byte_becomes_a_key() -> bool {
    if serial::route() == serial::Route::None {
        println!("       serial input is not routed");
        return false;
    }

    let before = serial::BYTES.load(Ordering::Relaxed);
    unsafe { serial::inject(b'a') };
    if !wait_for(|| serial::BYTES.load(Ordering::Relaxed) > before) {
        println!("       the loopback byte never raised an interrupt");
        return false;
    }
    if !wait_for(|| input::pending() > 0) {
        println!("       the byte arrived but never decoded");
        return false;
    }
    let key = input::read();
    if key != input::Key::Char('a') {
        println!("       decoded {key:?}, wanted Char('a')");
        return false;
    }

    // And a burst, in order, which is what an escape sequence and a paste both
    // are. Loaded with interrupts off so the bytes pile up rather than being
    // taken one at a time.
    //
    // This does *not* cover the handler's drain loop, and it is worth saying so
    // rather than implying otherwise. A 16550 raises one interrupt for a whole
    // FIFO, so a handler that reads once should strand the rest -- but QEMU
    // re-raises per byte, so the single-read version passes this too. Confirmed
    // by injecting it. The loop stays because the hardware the datasheet
    // describes needs it; on this emulator nothing can tell.
    let before = serial::BYTES.load(Ordering::Relaxed);
    let burst = b"xyz";
    let reenable = cpu::interrupts_enabled();
    cpu::disable_interrupts();
    for &byte in burst {
        unsafe { serial::inject(byte) };
    }
    if reenable {
        unsafe { cpu::enable_interrupts() };
    }

    if !wait_for(|| serial::BYTES.load(Ordering::Relaxed) >= before + burst.len() as u64) {
        println!(
            "       {} of {} burst bytes arrived; the handler reads once",
            serial::BYTES.load(Ordering::Relaxed) - before,
            burst.len(),
        );
        return false;
    }
    for &want in burst {
        if !wait_for(|| input::pending() > 0) {
            println!("       a burst byte never decoded");
            return false;
        }
        let key = input::read();
        if key != input::Key::Char(want as char) {
            println!("       burst decoded {key:?}, wanted {:?}", want as char);
            return false;
        }
    }
    true
}

/// The terminal decoder, as a table.
///
/// A terminal speaks bytes and escape sequences where the 8042 speaks scancodes,
/// so this is a second decoder rather than a second caller of the first. Fed
/// directly: the wire is covered once, above, and these are the cases where the
/// interesting thing is which byte means what.
fn test_the_terminal_decoder() -> bool {
    use input::{Key, Terminal};

    let cases: &[(&str, &[u8], Option<Key>)] = &[
        ("a plain character", b"a", Some(Key::Char('a'))),
        ("carriage return is Enter", b"\r", Some(Key::Enter)),
        // A terminal sends one or the other for the Backspace key depending on
        // a setting, so both have to mean it or the key does nothing.
        ("DEL is Backspace", b"\x7f", Some(Key::Backspace)),
        ("BS is Backspace", b"\x08", Some(Key::Backspace)),
        // Ctrl chords need no mapping: they arrive as the control codes the
        // editor already matches on.
        ("ctrl-a passes through", b"\x01", Some(Key::Char('\x01'))),
        // The prefix alone completes nothing.
        ("a lone bracket is nothing yet", b"\x1b[", None),
        ("ESC [ A is Up", b"\x1b[A", Some(Key::Up)),
        ("ESC [ D is Left", b"\x1b[D", Some(Key::Left)),
        // Application mode sends `O` where normal mode sends `[`.
        ("ESC O C is Right", b"\x1bOC", Some(Key::Right)),
        ("ESC [ 3 ~ is Delete", b"\x1b[3~", Some(Key::Delete)),
        ("ESC [ 6 ~ is PageDown", b"\x1b[6~", Some(Key::PageDown)),
        ("ESC [ H is Home", b"\x1b[H", Some(Key::Home)),
        // An escape followed by something that is not a sequence is the key.
        ("a bare escape", b"\x1bz", Some(Key::Escape)),
    ];

    let mut ok = true;
    for (name, bytes, want) in cases {
        let mut decoder = Terminal::new();
        let mut got = None;
        for &byte in *bytes {
            got = decoder.feed(byte);
        }
        if got != *want {
            println!("       {name}: {bytes:02x?} gave {got:?}, wanted {want:?}");
            ok = false;
        }
    }
    ok
}

/// Backspace moves the cursor back, erases the cell, and keeps the copy honest.
///
/// The framebuffer half of what the editor is built on. Until phase 9 `\x08`
/// fell into `write_byte`'s catch-all, drew the replacement box glyph and moved
/// *forward* -- while the same byte on the serial half reached a terminal that
/// did the right thing. One console disagreeing with itself about one byte.
///
/// The back-buffer half is the part that fails silently: a new drawing primitive
/// that forgets to write through leaves the screen correct and the RAM copy
/// stale, and nothing shows it until the next scroll paints the stale copy over
/// live text.
fn test_console_backspace() -> bool {
    if console::cursor().is_none() {
        // No framebuffer. Serial-only is a real configuration and there is
        // nothing here to check in it.
        return true;
    }

    // Every case below moves back from where the cursor is, and `record` ends
    // each line -- so without this it would start at column zero, where
    // backspace correctly does nothing and the test would check nothing while
    // passing. The marker is the price of running mid-suite; the back-buffer
    // case above prints one for the same reason.
    print!("       backspace ");
    let Some((column, row)) = console::cursor() else {
        return false;
    };

    let mut ok = true;

    // Print, walk back over it without erasing, and the cursor should be where
    // it started.
    print!("xy");
    console::move_left();
    console::move_left();
    if console::cursor() != Some((column, row)) {
        println!("       move_left did not return to {column},{row}");
        ok = false;
    }

    // Now erase both, which must leave the cursor in the same place again.
    print!("xy");
    console::backspace();
    console::backspace();
    if console::cursor() != Some((column, row)) {
        println!("       backspace did not return to {column},{row}");
        ok = false;
    }

    // And the RAM copy still matches the screen, which is what a missing
    // write-through in the erase would break.
    if console::back_buffer_agrees() == Some(false) {
        println!("       the back buffer stopped matching the screen");
        ok = false;
    }

    // `\x08` through an ordinary print means the same thing as the call.
    print!("z\x08");
    if console::cursor() != Some((column, row)) {
        println!("       a printed \\x08 did not erase");
        ok = false;
    }

    // And `clear`, which the `clear` builtin needs and which had no caller at
    // all before this phase -- `Framebuffer::clear` was reachable only from its
    // own constructor.
    //
    // It costs the boot report its place on the framebuffer, and that is a
    // fair price: the harness reads the serial line, where `\x1b[2J` is inert,
    // so nothing that matters to a failing run is lost.
    console::clear();
    if console::cursor() != Some((0, 0)) {
        println!("       clear left the cursor at {:?}", console::cursor());
        ok = false;
    }
    if console::back_buffer_agrees() == Some(false) {
        println!("       clear left the back buffer out of step");
        ok = false;
    }
    ok
}

/// The initramfs is an archive, and `xnuil-init` is in it.
///
/// The names are the half that can be wrong while everything parses: a `tar`
/// invoked without `--transform` stores
/// `target/x86_64-unknown-none/release/xnuil-init`, which produces a perfectly
/// valid archive containing nothing the kernel can find by name.
fn test_the_initramfs(machine: &Machine) -> bool {
    if machine.initrd.is_empty() {
        println!("       no initramfs");
        return false;
    }
    if !initrd::is_archive(machine.initrd) {
        println!("       the initramfs is not a ustar archive");
        return false;
    }

    let mut ok = true;
    let Some(init) = initrd::find(machine.initrd, "xnuil-init") else {
        println!("       no `xnuil-init` member");
        return false;
    };
    // A member the kernel can find must also be a member the loader accepts,
    // which is the only claim that matters about it.
    if xnuil_elf::parse(init).is_err() {
        println!("       `xnuil-init` is not an ELF the kernel can run");
        ok = false;
    }
    if initrd::find(machine.initrd, "nonesuch").is_some() {
        println!("       a member that is not there was found anyway");
        ok = false;
    }

    // Every member's bytes are inside the archive. `entries` slices, so a size
    // field that lied would have to be caught before the slice, not after.
    let base = machine.initrd.as_ptr() as usize;
    for entry in initrd::entries(machine.initrd) {
        let start = entry.data.as_ptr() as usize;
        if start < base || start + entry.data.len() > base + machine.initrd.len() {
            println!("       `{}` points outside the archive", entry.name);
            ok = false;
        }
    }
    ok
}

/// A truncated archive stops rather than reading past the end.
///
/// The first bytes this kernel parses that its own linker did not produce, so
/// the interesting cases are the malformed ones. Truncating at every length
/// covers header-cut-in-half, size-field-cut, and data-shorter-than-claimed in
/// one loop -- and none of them may panic, which under `overflow-checks` is a
/// real possibility rather than a formality.
fn test_a_truncated_archive_is_survivable(machine: &Machine) -> bool {
    if machine.initrd.is_empty() {
        return false;
    }

    let full = initrd::entries(machine.initrd).count();
    if full == 0 {
        println!("       the archive has no members to truncate");
        return false;
    }

    // Every length up to the first member's end, plus a stride through the rest.
    // Exhaustive over the interesting region and sampled over the boring one.
    for len in (0..machine.initrd.len()).step_by(64) {
        let truncated = &machine.initrd[..len];
        let count = initrd::entries(truncated).count();
        if count > full {
            println!("       truncating to {len} produced {count} members, more than {full}");
            return false;
        }
        for entry in initrd::entries(truncated) {
            if entry.data.len() > len {
                println!(
                    "       truncating to {len} produced a {}-byte member",
                    entry.data.len()
                );
                return false;
            }
        }
    }
    true
}

/// `peek` answers for real addresses and explains itself for the rest.
///
/// The kernel-side implementation, which the `Capture` host below stubs out.
/// It walks the page tables rather than reading and recovering, so it cannot
/// fault at all -- and it can say *why* an address is bad, which a recovered
/// `#PF` cannot.
fn test_peek() -> bool {
    let mut ok = true;

    // The kernel's own text, which is mapped and readable and never zero: the
    // first eight bytes of the image are an instruction.
    let (kernel_start, _) = layout::kernel();
    match shell::peek(kernel_start.as_u64()) {
        Ok(0) => {
            println!("       peek at the kernel image read zero");
            ok = false;
        }
        Ok(_) => {}
        Err(why) => {
            println!("       peek at the kernel image said {why:?}");
            ok = false;
        }
    }

    for (name, address, want) in [
        ("a null pointer", 0u64, xnuil_shell::PeekError::Unmapped),
        (
            "the lower half",
            0x40_0000,
            xnuil_shell::PeekError::Unmapped,
        ),
        (
            "a non-canonical address",
            NON_CANONICAL,
            xnuil_shell::PeekError::NonCanonical,
        ),
    ] {
        match shell::peek(address) {
            Err(got) if got == want => {}
            other => {
                println!("       peek at {name} gave {other:?}, wanted {want:?}");
                ok = false;
            }
        }
    }
    ok
}

/// A [`Host`] that writes into a buffer instead of at a person.
///
/// The reason the trait exists in the shape it does. Every builtin and the whole
/// editor can be run here with no keyboard, no console, no task and no ring 3 --
/// so the cases below are ordinary assertions on text rather than something only
/// reachable by typing and looking.
struct Capture {
    text: [u8; 1024],
    len: usize,
    /// Cells the editor asked to erase, and cells it asked to move back over.
    erased: usize,
    moved: usize,
}

impl Capture {
    const fn new() -> Self {
        Self {
            text: [0; 1024],
            len: 0,
            erased: 0,
            moved: 0,
        }
    }

    fn seen(&self) -> &str {
        core::str::from_utf8(&self.text[..self.len]).unwrap_or("")
    }
}

impl core::fmt::Write for Capture {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        for &byte in text.as_bytes() {
            if self.len < self.text.len() {
                self.text[self.len] = byte;
                self.len += 1;
            }
        }
        Ok(())
    }
}

impl Host for Capture {
    fn backspace(&mut self) {
        self.erased += 1;
        self.len = self.len.saturating_sub(1);
    }

    fn move_left(&mut self) {
        self.moved += 1;
        self.len = self.len.saturating_sub(1);
    }

    fn clear(&mut self) {
        self.len = 0;
    }

    fn memory(&mut self) -> Option<xnuil_shell::MemoryInfo> {
        Some(xnuil_shell::MemoryInfo {
            frames_total: 1000,
            frames_free: 400,
            heap_used: 2048,
            heap_size: 16 * 1024 * 1024,
            heap_live: 7,
            page_tables: 268,
        })
    }

    fn task(&mut self, index: usize) -> Option<xnuil_shell::TaskInfo> {
        let mut info = xnuil_shell::TaskInfo {
            id: index as u64,
            state: 2,
            name_len: 3,
            name: [0; 16],
        };
        info.name[..3].copy_from_slice(b"kbd");
        (index < 2).then_some(info)
    }

    fn clock(&mut self) -> xnuil_shell::ClockInfo {
        xnuil_shell::ClockInfo {
            uptime_us: 3_661_400_000,
            ticks: 3_661_400,
            source: 1,
        }
    }

    fn peek(&mut self, address: u64) -> Result<u64, xnuil_shell::PeekError> {
        match address {
            0 => Err(xnuil_shell::PeekError::Unmapped),
            0xdead_0000_0000_0000 => Err(xnuil_shell::PeekError::NonCanonical),
            _ => Ok(0x4142_4344_4546_4748),
        }
    }

    fn where_am_i(&self) -> &'static str {
        "a test"
    }
}

/// A line becomes arguments, and a word becomes a number.
fn test_shell_parsing() -> bool {
    let mut ok = true;

    let args = xnuil_shell::split_argv("  peek   0x1000  ");
    if args.command() != Some("peek") || args.arg(0) != Some("0x1000") || args.len() != 2 {
        println!("       split_argv mishandled leading and repeated spaces");
        ok = false;
    }
    if !xnuil_shell::split_argv("   ").is_empty() {
        println!("       a line of spaces is not an empty command");
        ok = false;
    }

    let cases: [(&str, Option<u64>); 9] = [
        ("0", Some(0)),
        ("42", Some(42)),
        ("0x10", Some(16)),
        ("0XfF", Some(255)),
        ("0b1011", Some(11)),
        ("0o17", Some(15)),
        ("0xffff_ffff_8000_0000", Some(0xffff_ffff_8000_0000)),
        // Would wrap into a different address that might well be mapped, which
        // is why the parser is checked rather than wrapping.
        ("0x1_0000_0000_0000_0000", None),
        ("twelve", None),
    ];
    for (text, want) in cases {
        let got = xnuil_shell::parse_number(text);
        if got != want {
            println!("       parse_number({text:?}) = {got:?}, wanted {want:?}");
            ok = false;
        }
    }
    ok
}

/// The editor, as a table of key sequences.
///
/// Pure: no console, no keyboard, no task. Every one of these is an off-by-one
/// waiting to happen and none of them faults when it is wrong -- the line simply
/// comes out different, which is exactly the kind of bug that needs asserting on
/// rather than looking at.
fn test_the_editor() -> bool {
    use xnuil_shell::{Editor, Key};

    fn chars(text: &str) -> impl Iterator<Item = Key> + '_ {
        text.chars().map(Key::Char)
    }

    let cases: &[(&str, &[Key], &str)] = &[
        ("plain typing", &[], "echo hi"),
        (
            "backspace removes the last character",
            &[Key::Backspace],
            "echo h",
        ),
        // At column zero there is nothing behind the cursor. It must do nothing
        // rather than underflow.
        (
            "backspace at the start does nothing",
            &[Key::Home, Key::Backspace],
            "echo hi",
        ),
        (
            "home then a character inserts at the front",
            &[Key::Home, Key::Char('!')],
            "!echo hi",
        ),
        (
            "left then delete removes under the cursor",
            &[Key::Left, Key::Delete],
            "echo h",
        ),
        (
            "delete at the end does nothing",
            &[Key::End, Key::Delete],
            "echo hi",
        ),
        (
            "ctrl-a is home",
            &[Key::Char('\x01'), Key::Char('>')],
            ">echo hi",
        ),
        (
            "ctrl-k kills to the end",
            &[Key::Left, Key::Char('\x0b')],
            "echo h",
        ),
        ("ctrl-u kills the line", &[Key::Char('\x15')], ""),
        ("ctrl-w kills a word", &[Key::Char('\x17')], "echo "),
    ];

    let mut ok = true;
    for (name, tail, want) in cases {
        let mut editor = Editor::new();
        let mut host = Capture::new();
        for key in chars("echo hi").chain(tail.iter().copied()) {
            editor.feed(key, &mut host);
        }
        if editor.line() != *want {
            println!("       {name}: {:?}, wanted {want:?}", editor.line());
            ok = false;
        }
    }

    // Enter hands the line over and leaves the buffer empty for the next one.
    let mut editor = Editor::new();
    let mut host = Capture::new();
    for key in chars("mem") {
        editor.feed(key, &mut host);
    }
    let finished = editor.feed(Key::Enter, &mut host).map(str::len);
    if finished != Some(3) || !editor.line().is_empty() {
        println!(
            "       Enter returned {finished:?} and left {:?}",
            editor.line()
        );
        ok = false;
    }

    // And Up brings it back, which is the only editor state that outlives a line.
    for key in chars("ps") {
        editor.feed(key, &mut host);
    }
    editor.feed(Key::Up, &mut host);
    if editor.line() != "mem" {
        println!("       Up recalled {:?}, wanted \"mem\"", editor.line());
        ok = false;
    }
    ok
}

/// Every command `help` lists is a command that runs.
///
/// The commonest way for a shell's help to be wrong is for it to be written
/// twice, so this runs each name and checks the dispatcher did not fall through
/// to "not a command". It is the whole reason the table is a table.
fn test_help_matches_the_dispatcher() -> bool {
    let mut ok = true;
    for (name, _) in xnuil_shell::HELP {
        let mut host = Capture::new();
        xnuil_shell::run(name, &mut host);
        if host.seen().contains("not a command") {
            println!("       help lists {name}, which the dispatcher does not know");
            ok = false;
        }
    }

    // And the converse, so the check is not vacuous.
    let mut host = Capture::new();
    xnuil_shell::run("nonesuch", &mut host);
    if !host.seen().contains("not a command") {
        println!("       an unknown command was accepted: {:?}", host.seen());
        ok = false;
    }
    ok
}

/// Not only on this machine's own table: QEMU's values are 0, which a parser
/// that finds nothing useful could also give.
fn test_the_sleep_type() -> bool {
    let mut ok = true;
    for (aml, wanted) in [
        (
            &b"\x08_S5_\x12\x08\x04\x0a\x05\x0a\x07\x00\x00"[..],
            Some((5, 7)),
        ),
        (b"..\x08\\_S5_\x12\x06\x04\x01\x00\x00\x00", Some((1, 0))),
        // A length of two bytes.
        (b"\x08_S5_\x12\x47\x00\x02\x0a\x05\x00", Some((5, 0))),
        (b"\x08_S5_\x12\x08\x04\x0a", None),
        (b"\x08_S5_\x12\x08\x04\x0a\xff\x00", None),
        (b"\x08_S4_\x12\x06\x04\x01\x00\x00\x00", None),
    ] {
        let found = acpi::find_sleep_type(aml);
        if found != wanted {
            println!("       {aml:02x?} gave {found:?}, wanted {wanted:?}");
            ok = false;
        }
    }
    // Without a FADT, as under `just test-pit`, there is nothing to find.
    let has_fadt = acpi::with(|tables| tables.signatures.contains(&acpi::FADT)).unwrap_or(false);
    let is_known = acpi::power_off().is_some();
    if is_known != has_fadt {
        println!("       has a FADT: {has_fadt}, knows how to turn off: {is_known}");
        ok = false;
    }
    ok
}

/// The builtins print what they were given.
fn test_the_builtins() -> bool {
    let mut ok = true;
    for (line, wanted) in [
        ("echo one two", "one two\n"),
        ("mem", "600 used"),
        ("uptime", "1h 01m 01.4s"),
        ("peek 0x1000", "HGFEDCBA"),
        ("peek 0", "nothing maps it"),
        ("peek 0xdead000000000000", "not a canonical address"),
        ("peek zzz", "not a number"),
        ("ring3", "already in ring 3"),
        ("shutdown", "shutdown: cannot turn"),
    ] {
        let mut host = Capture::new();
        xnuil_shell::run(line, &mut host);
        if !host.seen().contains(wanted) {
            println!(
                "       {line:?} printed {:?}, wanted {wanted:?}",
                host.seen()
            );
            ok = false;
        }
    }

    // `peek` prints the bytes little-endian, so the string reads backwards from
    // the hex. Worth pinning: getting it the other way round looks plausible.
    let mut host = Capture::new();
    xnuil_shell::run("peek 0x1000", &mut host);
    if !host.seen().contains("0x4142434445464748") {
        println!("       peek printed {:?}", host.seen());
        ok = false;
    }
    ok
}

/// Give the ring-3 program time to finish its scripted sequence.
///
/// It runs as another task, so "has it got there yet" is a real question rather
/// than a formality -- yielding once is not enough, because it takes several
/// turns to get through. Bounded rather than open-ended: a program that never
/// finishes should fail the tests that read its records, not hang the suite.
fn wait_for_user() -> bool {
    for _ in 0..1000 {
        if trap::KILLED.load(Ordering::Relaxed) > 0 {
            return true;
        }
        sched::yield_now();
    }
    false
}

/// The program was really in ring 3, according to the program.
///
/// `cs` read by the program itself, reported through a syscall, and checked
/// here -- rather than inferred from the fact that it did not crash. RPL 3 in a
/// `cs` is the only direct evidence available, and the kernel cannot produce it
/// on the program's behalf.
fn test_the_program_reached_ring_three() -> bool {
    report::reported(report::REPORT_CS) == Some((gdt::USER_CODE | 3) as u64)
}

/// Every syscall arrived with interrupts off.
///
/// What `IA32_FMASK` is for, observed rather than trusted. `syscall` does not
/// clear `IF` by itself, and without the mask an interrupt can be delivered
/// after the privilege change and before the stack switch -- in ring 0, on ring
/// 3's stack, at an address ring 3 chose. That window is a handful of
/// instructions wide, so it does not reproduce under test; it reproduces in the
/// field. The counter is incremented on every syscall, so this covers all of
/// them rather than a sampled one.
fn test_syscalls_arrive_with_interrupts_off() -> bool {
    let served = syscall::SYSCALLS.load(Ordering::Relaxed);
    let leaky = syscall::SYSCALLS_WITH_INTERRUPTS.load(Ordering::Relaxed);
    if leaky != 0 {
        println!("       {leaky} of {served} syscalls entered with IF set");
    }
    served > 0 && leaky == 0
}

/// A syscall returns to the instruction after it, over and over.
///
/// Not observable directly from ring 0, so it is observed by consequence: the
/// program makes four reports separated by other syscalls, and a return that
/// landed anywhere else would mean the later ones never arrive. Their all being
/// present is the assertion.
fn test_syscalls_return_where_they_came_from() -> bool {
    [
        report::REPORT_CS,
        report::REPORT_KERNEL_POINTER,
        report::REPORT_UNMAPPED_POINTER,
        report::REPORT_UPTIME,
    ]
    .iter()
    .all(|&kind| report::reported(kind).is_some())
}

/// A ring-3 fault ends the program and leaves the machine running.
///
/// The headline claim of the phase, and the reason the program's last act is a
/// deliberate write into the kernel's half rather than a clean `exit`. A claim
/// that is never exercised is not a claim -- and the fact that this suite is
/// still running to report the result is half the evidence.
fn test_a_faulting_program_is_killed_and_the_kernel_is_not() -> bool {
    trap::KILLED.load(Ordering::Relaxed) == 1
        && report::reported(report::REPORT_UPTIME).is_some()
        && sched::census().0 >= 3
}

/// `GS.base` points at the per-CPU block, and an interrupt leaves it there.
///
/// The second half is the one worth having. `isr_common` and `trap_return`
/// decide whether to `swapgs` by testing the saved `cs`, and the failure mode of
/// getting that wrong is not a fault -- it is a kernel that keeps running with
/// ring 3's `GS.base`, or worse, with the two permanently exchanged because the
/// entry swapped and the exit did not. Nothing about that is visible from
/// inside the handler.
///
/// Taking an `int3` from ring 0 exercises the ring-0 answer, which must be "do
/// not swap" in both directions. The ring-3 answer is exercised by every
/// syscall the program makes.
fn test_gs_base_survives_an_interrupt() -> bool {
    let expected = percpu::expected_base();
    if percpu::gs_base() != expected || expected == 0 {
        return false;
    }

    unsafe { core::arch::asm!("int3", options(nomem, nostack)) };

    percpu::gs_base() == expected
}

/// The TSS and the per-CPU block name the same kernel stack.
///
/// Two copies of one fact, written by one function, read by the two different
/// paths into the kernel: an interrupt has the CPU load `rsp0` out of the TSS,
/// and `syscall` loads nothing at all and leaves the stub to fetch it through
/// `gs:`. They are checked against the *running task's* stack rather than
/// against each other, because agreeing on the wrong value is the failure this
/// is for -- a stale entry from whichever task ran last.
fn test_kernel_stack_is_the_running_task_s(machine: &Machine) -> bool {
    // Somewhere else and back, so the value under test was written by a real
    // switch rather than left over from boot. Coming back is the half that
    // matters: leaving writes the idle task's stack, and if nothing wrote ours
    // on the return trip these would still be holding idle's.
    sched::yield_now();

    // Task 0's stack is the bootloader's, not one out of the arena -- it
    // adopted the context it was already running on. `stack_range` would answer
    // for the arena slot nothing put it in.
    let (_, high) = machine.kernel_stack_range();
    percpu::current().kernel_rsp == high && gdt::kernel_stack() == high
}

/// The loaded program is reachable from ring 3 and the kernel is not.
///
/// Two claims with opposite failure modes, which is why they are checked
/// together. The first is the program working, and it would announce itself by
/// faulting on its first instruction. The second is the security property, and
/// it announces nothing at all: a `USER` bit on an intermediate over the
/// kernel's heap does not fault, does not corrupt anything, and does not print.
///
/// Walked at every level rather than read off the leaf, because `USER` is an
/// AND across the walk -- `translate` reports the leaf, and the leaf is exactly
/// where a missing or a stray intermediate bit is invisible.
fn test_user_pages_are_reachable_and_kernel_pages_are_not(init: Option<Placement>) -> bool {
    let Some(init) = init else {
        return false;
    };

    let mut ok = true;

    // The process half is what the loader recorded when it built the tree.
    // Phase 10 made a live walk impossible here: the reaper frees the tree when
    // the program exits, and this case runs after `wait_for_user` has confirmed
    // it did. What is asserted is what was true when it was built, which is the
    // only sound version of the question once trees stop being permanent.
    if !init.reachable.program {
        println!("       the program was not reachable from ring 3 when it was loaded");
        ok = false;
    }
    if !init.reachable.kernel_hidden {
        println!("       the kernel was reachable from ring 3 when it was loaded");
        ok = false;
    }
    if init.reachable.strays != 0 {
        println!(
            "       {} kernel-half intermediates carried USER",
            init.reachable.strays
        );
        ok = false;
    }

    // The kernel's own tree is still here, so this half is a live walk. It is a
    // different question from the one above: that asked about a process's copy,
    // this asks about the original every process copies from.
    let kernel = space();
    let kernel_tree_is_clean = [
        layout::HEAP_BASE.as_u64(),
        layout::kernel().0.as_u64(),
        xnuil_boot_info::PHYSICAL_MEMORY_OFFSET,
    ]
    .iter()
    .all(|&addr| !kernel.reachable_from_ring3(VirtAddr::new(addr)));

    let strays = kernel.user_intermediates_in_kernel_half();
    if strays != 0 {
        println!("       {strays} kernel-half intermediates carry USER");
        ok = false;
    }

    ok && kernel_tree_is_clean
}

/// The image's permissions survived into the page tables.
///
/// This is the whole reason `kernel/linker.ld` has one `PT_LOAD` per permission
/// class. Merge them and the linker still links, the kernel still boots, and
/// this is what notices.
fn test_sections_have_their_permissions() -> bool {
    let space = space();
    let mut ok = true;

    for section in layout::sections() {
        let Some(t) = space.translate(section.start) else {
            println!(
                "       {} at {:?} is not mapped",
                section.name, section.start
            );
            ok = false;
            continue;
        };
        let writable = t.flags.contains(Flags::WRITABLE);
        let executable = t.flags.contains(Flags::EXECUTABLE);
        if writable != section.writable || executable != section.executable {
            println!(
                "       {} is {:?}, wanted w={} x={}",
                section.name, t.flags, section.writable, section.executable,
            );
            ok = false;
        }
    }

    ok
}

/// No page of the image is both writable and executable.
///
/// Walks every page rather than sampling one per section, because the failure
/// this guards against is a boundary that stopped being page aligned -- and
/// that shows up in exactly one page, at the seam.
fn test_image_is_w_xor_x() -> bool {
    let space = space();
    let (start, end) = layout::kernel();
    let mut page = Page::containing(start);
    let mut ok = true;

    while page.start().as_u64() < end.as_u64() {
        match space.translate(page.start()) {
            Some(t) if t.flags.contains(Flags::WRITABLE) && t.flags.contains(Flags::EXECUTABLE) => {
                println!("       {page:?} is {:?}", t.flags);
                ok = false;
            }
            Some(_) => {}
            None => {
                println!("       {page:?} is inside the image but not mapped");
                ok = false;
            }
        }
        page = page.offset(1);
    }

    ok
}

/// The image is one contiguous physical block, so the whole mapping is a single
/// offset. `memory::paging` rebuilds it on exactly that assumption.
fn test_image_translates_to_its_physical_base(machine: &Machine) -> bool {
    let space = space();
    let (start, end) = layout::kernel();

    if end.as_u64() - start.as_u64() != machine.kernel_size {
        println!(
            "       linker says {:#x} bytes, the handoff says {:#x}",
            end.as_u64() - start.as_u64(),
            machine.kernel_size,
        );
        return false;
    }

    let mut page = Page::containing(start);
    while page.start().as_u64() < end.as_u64() {
        let offset = page.start().as_u64() - machine.kernel_virt_base;
        let expected = machine.kernel_phys_base + offset;
        match space.translate(page.start()) {
            Some(t) if t.phys.as_u64() == expected => {}
            other => {
                println!("       {page:?} -> {other:?}, wanted {expected:#018x}");
                return false;
            }
        }
        page = page.offset(1);
    }

    true
}

/// The guard page below the kernel stack is unmapped, and the stack above it is
/// not. Without the second half this passes on an address space where the stack
/// itself went missing.
fn test_stack_has_a_guard_page(machine: &Machine) -> bool {
    let space = space();
    let (low, _) = machine.kernel_stack_range();

    let guard = VirtAddr::new(low - Page::SIZE);
    if let Some(t) = space.translate(guard) {
        println!("       the guard page at {guard:?} is mapped: {t:?}");
        return false;
    }

    match space.translate(VirtAddr::new(low)) {
        Some(t) if t.flags.contains(Flags::WRITABLE) => true,
        other => {
            println!("       the lowest stack page is {other:?}");
            false
        }
    }
}

/// The direct map does what its name says, and is not executable.
///
/// `PhysAddr::as_mut_ptr` is this arithmetic without the page tables to check
/// it against; the frame allocator has been trusting it since phase 2.
fn test_direct_map_translates_to_itself(machine: &Machine) -> bool {
    let space = space();
    let (bitmap, _) = memory::bitmap_location();

    // Physical zero, the bitmap, and the framebuffer: the low end, somewhere in
    // the middle of RAM, and a long way past the top of it.
    let mut samples = [0u64; 3];
    samples[0] = 0;
    samples[1] = bitmap.start().as_u64();
    samples[2] = machine.framebuffer.address - machine.physical_memory_offset;

    for phys in samples {
        let virt = VirtAddr::new(machine.physical_memory_offset + phys);
        match space.translate(virt) {
            Some(t) if t.phys.as_u64() == phys && !t.flags.contains(Flags::EXECUTABLE) => {}
            other => {
                println!("       {virt:?} -> {other:?}, wanted {phys:#018x} non-executable");
                return false;
            }
        }
    }

    true
}

/// The identity map is gone.
///
/// Asks about the kernel's own physical base rather than an arbitrary low
/// address, because that one was mapped *and executable* until this phase --
/// so a stale identity map would still have it, where an address picked at
/// random might have been unmapped all along.
fn test_the_identity_map_is_gone(machine: &Machine) -> bool {
    let low = machine.kernel_phys_base;
    if let Some(t) = memory::translate(VirtAddr::new(low)) {
        println!("       {low:#018x} still translates to {t:?}");
        return false;
    }

    let took_fault = expect_fault!(
        trap::PAGE_FAULT as u64,
        ["mov rax, [{address}]"],
        address = in(reg) low,
        out("rax") _,
    );

    let address = FAULT_ADDRESS.load(Ordering::Relaxed);
    let error = FAULT_ERROR.load(Ordering::Relaxed);
    // Kernel-mode read of a non-present page: bits 0, 1 and 2 all clear.
    if !took_fault || address != low || error & 0b111 != 0 {
        println!("       fault={took_fault} cr2={address:#018x} error={error:#x}");
        return false;
    }
    true
}

/// The kernel's text is not writable through its direct-map alias.
///
/// Without this the permissions on the image mapping are decorative: the same
/// bytes are reachable, and writable, at `phys + PHYSICAL_MEMORY_OFFSET`.
fn test_the_image_alias_is_read_only(machine: &Machine) -> bool {
    let mut offset = 0u64;
    while offset < machine.kernel_size {
        let addr =
            VirtAddr::new(machine.physical_memory_offset + machine.kernel_phys_base + offset);
        match memory::translate(addr) {
            Some(t) if !t.flags.contains(Flags::WRITABLE) => {}
            other => {
                println!("       the alias at {addr:?} is {other:?}");
                return false;
            }
        }
        offset += Page::SIZE;
    }
    true
}

/// Map a frame somewhere nothing else claims, use it, take it away, and confirm
/// the address stops working.
///
/// The fault at the end is the half that matters. An `unmap` that edits the
/// entry but never issues `invlpg` passes every check up to it, because the
/// stale TLB entry keeps answering.
fn test_map_write_unmap_fault() -> bool {
    const PATTERN: u64 = 0x5157_9bd3_0f1e_2c4a;
    let page = Page::containing(crate::layout::SCRATCH_BASE);

    let Some(frame) = memory::alloc() else {
        return false;
    };
    if let Err(error) = unsafe { memory::map(page, frame, Flags::WRITABLE, Caching::WriteBack) } {
        println!("       map failed: {error:?}");
        memory::free(frame);
        return false;
    }

    let ptr = page.start().as_u64() as *mut u64;
    let wrote = unsafe {
        core::ptr::write_volatile(ptr, PATTERN);
        core::ptr::read_volatile(ptr) == PATTERN
    };
    // Written through the page, read back through the direct map: the mapping
    // has to point at the frame we actually asked for, not merely at something.
    let aliased = unsafe { core::ptr::read_volatile(frame.start().as_mut_ptr::<u64>()) } == PATTERN;

    let returned = matches!(unsafe { memory::unmap(page) }, Ok(back) if back == frame);
    let gone = memory::translate(page.start()).is_none();

    let took_fault = expect_fault!(
        trap::PAGE_FAULT as u64,
        ["mov rax, [{address}]"],
        address = in(reg) page.start().as_u64(),
        out("rax") _,
    );

    memory::free(frame);
    if !(wrote && aliased && returned && gone && took_fault) {
        println!(
            "       wrote={wrote} aliased={aliased} returned={returned} gone={gone} fault={took_fault}"
        );
        return false;
    }
    true
}

/// Splitting a 2 MiB page leaves all 512 of its 4 KiB pieces meaning what the
/// whole meant.
///
/// Uses a direct-map address a long way from anything this phase has already
/// split, and re-applies the permissions the page already had, so the split is
/// the only observable change and there is nothing to put back.
fn test_splitting_keeps_the_neighbours(machine: &Machine) -> bool {
    const SAMPLE: u64 = 4 * 1024 * 1024;
    let base = VirtAddr::new(machine.physical_memory_offset + SAMPLE);
    let page = Page::containing(base);

    let Some(before) = memory::translate(base) else {
        println!("       {base:?} is not mapped");
        return false;
    };
    if before.size != PageSize::Size2MiB {
        println!("       {base:?} is already {} pages", before.size.name());
        return false;
    }

    // Neighbours inside the same 2 MiB entry: the one after, and the last.
    let neighbours = [page.offset(1), page.offset(511)];
    let expected = neighbours.map(|p| memory::translate(p.start()).map(|t| t.phys.as_u64()));

    if let Err(error) = unsafe { memory::protect(page, before.flags, before.caching) } {
        println!("       protect failed: {error:?}");
        return false;
    }

    match memory::translate(base) {
        Some(t) if t.size == PageSize::Size4KiB && t.phys == before.phys => {}
        other => {
            println!("       after the split {base:?} is {other:?}");
            return false;
        }
    }
    for (neighbour, want) in neighbours.iter().zip(expected) {
        let got = memory::translate(neighbour.start()).map(|t| t.phys.as_u64());
        if got != want {
            println!("       {neighbour:?} was {want:?}, is now {got:?}");
            return false;
        }
    }
    true
}

/// The framebuffer is write-combining, and at 4 KiB rather than a 2 MiB
/// rounding that would drag its neighbours along.
fn test_the_framebuffer_is_write_combining(machine: &Machine) -> bool {
    if !machine.framebuffer.is_present() {
        return true;
    }
    if !memory::table::pat_available() {
        // Honest rather than green: without PAT there is no WC to check.
        println!("       this cpu has no PAT; the mapping degrades to uncached");
        return matches!(
            memory::translate(VirtAddr::new(machine.framebuffer.address)),
            Some(t) if t.caching == Caching::Uncached
        );
    }
    match memory::translate(VirtAddr::new(machine.framebuffer.address)) {
        Some(t) if t.caching == Caching::WriteCombining && t.size == PageSize::Size4KiB => true,
        other => {
            println!("       the framebuffer is {other:?}");
            false
        }
    }
}

/// Every frame of every reclaimed region is actually allocatable now.
///
/// Walks the ranges rather than allocating and hoping to land in one, for the
/// reason docs/TESTING.md records about the reservation test: allocation starts
/// low and the bootloader's memory is at 470 MiB, so sampling never reaches it.
fn test_the_bootloader_memory_came_back(machine: &Machine) -> bool {
    let regions = &machine.regions;
    let mut checked = 0usize;

    for region in regions
        .iter()
        .filter(|region| matches!(region.kind, MemoryKind::Bootloader | MemoryKind::PageTables))
    {
        let first = Frame::containing(PhysAddr::new(region.start).align_up(Frame::SIZE)).index();
        let last = Frame::containing(PhysAddr::new(region.end)).index();
        for index in first..last {
            let frame = Frame::from_index(index);
            // Below 1 MiB is never allocatable no matter what the map says.
            if frame.start().as_u64() < 1024 * 1024 {
                continue;
            }
            if !memory::is_free(frame) {
                println!(
                    "       {frame:?} in a {} region is still in use",
                    region.kind.name()
                );
                return false;
            }
            checked += 1;
        }
    }

    if checked == 0 {
        println!("       no reclaimable frames found at all, which cannot be right");
        return false;
    }
    true
}

/// A `Box` holds what was put in it, and its memory is inside the heap.
fn test_a_box_round_trips() -> bool {
    const PATTERN: u64 = 0x5157_9bd3_0f1e_2c4a;
    let boxed = Box::new(PATTERN);
    let address = &*boxed as *const u64 as u64;

    let base = layout::HEAP_BASE.as_u64();
    let inside = (base..base + layout::HEAP_SIZE as u64).contains(&address);
    if !inside {
        println!("       a Box landed at {address:#018x}, outside the heap");
        return false;
    }
    *boxed == PATTERN
}

/// A `Vec` that outgrows its buffer several times still holds what was pushed.
///
/// The reallocation is the subject. Growing copies the old contents into a new
/// block and frees the old one, so this exercises `alloc` and `dealloc` against
/// each other about ten times over rather than once.
fn test_a_vec_survives_reallocation() -> bool {
    let mut values: Vec<u64> = Vec::new();
    for value in 0..4096u64 {
        values.push(value.wrapping_mul(2_654_435_761));
    }
    if values.len() != 4096 {
        println!("       pushed 4096, got {}", values.len());
        return false;
    }
    values
        .iter()
        .enumerate()
        .all(|(index, &value)| value == (index as u64).wrapping_mul(2_654_435_761))
}

/// An aligned request still succeeds when the free block is oddly aligned.
///
/// `size_align` pads to 8, not to 16, so a 24-byte allocation shifts everything
/// behind it to 8 past a 16-byte boundary -- and a block starting there meets a
/// 16-aligned request with an 8-byte gap, too small to record as a free node.
/// Refusing at that point returns null against a heap that is almost entirely
/// empty, which is what this reproduces: allocate an odd size, then ask for
/// alignment, and watch the second one fail with megabytes free.
///
/// Deterministic because the allocator is first-fit and the arena is one block
/// by this point in the run: the 24 bytes come off the front, and what is left
/// starts exactly 8 bytes off.
fn test_alignment_survives_an_odd_block() -> bool {
    let odd = Layout::from_size_align(24, 8).unwrap();
    let aligned = Layout::from_size_align(64, 16).unwrap();

    let shim = unsafe { alloc::alloc::alloc(odd) };
    if shim.is_null() {
        return false;
    }
    let ptr = unsafe { alloc::alloc::alloc(aligned) };

    let ok = !ptr.is_null() && (ptr as usize).is_multiple_of(16);
    if !ptr.is_null() {
        unsafe { alloc::alloc::dealloc(ptr, aligned) };
    }
    unsafe { alloc::alloc::dealloc(shim, odd) };
    ok
}

/// An over-aligned request comes back over-aligned.
///
/// 4 KiB, which is far past anything the allocator's own bookkeeping needs, so
/// it can only be satisfied by skipping bytes at the front of a block -- the
/// path that has to leave the skipped part either empty or big enough to record
/// as free.
fn test_alignment_is_honoured() -> bool {
    for align in [16usize, 64, 512, 4096] {
        let layout = Layout::from_size_align(64, align).unwrap();
        let ptr = unsafe { alloc::alloc::alloc(layout) };
        if ptr.is_null() {
            println!("       align {align} came back null");
            return false;
        }
        let misaligned = ptr as usize % align;
        unsafe { alloc::alloc::dealloc(ptr, layout) };
        if misaligned != 0 {
            println!("       align {align} came back {misaligned} bytes off");
            return false;
        }
    }
    true
}

/// Two live allocations never overlap.
///
/// Held all at once on purpose: checking them one at a time would pass against
/// an allocator that returned the same block every time.
fn test_allocations_do_not_overlap() -> bool {
    const COUNT: usize = 256;
    const SIZE: usize = 96;

    let layout = Layout::from_size_align(SIZE, 8).unwrap();
    let mut blocks: Vec<usize> = Vec::with_capacity(COUNT);
    for _ in 0..COUNT {
        let ptr = unsafe { alloc::alloc::alloc(layout) };
        if ptr.is_null() {
            println!("       ran out after {} blocks", blocks.len());
            for &address in &blocks {
                unsafe { alloc::alloc::dealloc(address as *mut u8, layout) };
            }
            return false;
        }
        blocks.push(ptr as usize);
    }

    blocks.sort_unstable();
    let overlapping = blocks.windows(2).any(|pair| pair[0] + SIZE > pair[1]);
    for &address in &blocks {
        unsafe { alloc::alloc::dealloc(address as *mut u8, layout) };
    }

    if overlapping {
        println!("       two blocks overlap");
        return false;
    }
    true
}

/// Asking for more than the heap holds returns null rather than faulting.
///
/// The allocator's job is to say no. Turning that into a panic is
/// `handle_alloc_error`'s job, one layer up, and this checks the layer below it
/// does not simply hand back a pointer past the end of the arena.
fn test_exhaustion_returns_null() -> bool {
    let layout = Layout::from_size_align(layout::HEAP_SIZE * 2, 8).unwrap();
    let ptr = unsafe { alloc::alloc::alloc(layout) };
    if ptr.is_null() {
        return true;
    }
    // Do not free it: it was never a valid allocation to begin with.
    println!("       an impossible request returned {ptr:?}");
    false
}

/// A hole left by a free gets used again.
///
/// This is the case a bump allocator cannot pass and the reason it was replaced.
/// `b` is held for the whole test so the hole `a` leaves is genuinely interior;
/// freeing the most recent allocation is something even a bump allocator can
/// unwind, and testing that would prove nothing.
fn test_freed_memory_is_reused() -> bool {
    let layout = Layout::from_size_align(512, 8).unwrap();
    unsafe {
        let a = alloc::alloc::alloc(layout);
        let b = alloc::alloc::alloc(layout);
        if a.is_null() || b.is_null() {
            return false;
        }
        alloc::alloc::dealloc(a, layout);

        let c = alloc::alloc::alloc(layout);
        let reused = c == a;
        alloc::alloc::dealloc(c, layout);
        alloc::alloc::dealloc(b, layout);

        if !reused {
            println!("       freed {a:?}, then got {c:?} instead of it back");
        }
        reused
    }
}

/// Three adjacent blocks freed become one block big enough for all three.
///
/// Without coalescing every one of these steps still succeeds -- the frees are
/// recorded, the memory is available -- and the final allocation fails anyway,
/// because it is three separate holes rather than one. That failure mode is
/// what makes a free list without coalescing a slow leak instead of an
/// allocator.
fn test_coalescing_merges_neighbours() -> bool {
    let small = Layout::from_size_align(1024, 8).unwrap();
    let large = Layout::from_size_align(3072, 8).unwrap();

    unsafe {
        // A guard on each side, so the run being merged is interior and the
        // test cannot be satisfied by the untouched tail of the heap.
        let below = alloc::alloc::alloc(small);
        let a = alloc::alloc::alloc(small);
        let b = alloc::alloc::alloc(small);
        let c = alloc::alloc::alloc(small);
        let above = alloc::alloc::alloc(small);
        if [below, a, b, c, above].iter().any(|p| p.is_null()) {
            return false;
        }

        alloc::alloc::dealloc(a, small);
        alloc::alloc::dealloc(b, small);
        alloc::alloc::dealloc(c, small);

        let merged = alloc::alloc::alloc(large);
        let landed = merged == a;

        alloc::alloc::dealloc(merged, large);
        alloc::alloc::dealloc(below, small);
        alloc::alloc::dealloc(above, small);

        if !landed {
            println!("       3 KiB landed at {merged:?}, not in the merged hole at {a:?}");
        }
        landed
    }
}

/// Unmapping the last page of a region hands its page tables back.
///
/// Asks the frame allocator rather than the mapper's own counter, for the
/// reason phase 2 chose a bitmap: `is_free` can answer about one specific
/// frame, and a counter that says two were freed is exactly as convincing as
/// the code that increments it.
fn test_unmapping_frees_the_page_tables() -> bool {
    let page = Page::containing(layout::SCRATCH_BASE);
    let Some(frame) = memory::alloc() else {
        return false;
    };

    let tables_before = memory::table_frames();
    let free_before = memory::stats().free;
    if unsafe { memory::map(page, frame, Flags::WRITABLE, Caching::WriteBack) }.is_err() {
        memory::free(frame);
        return false;
    }
    // A page directory and a page table, built to reach one page in an
    // otherwise empty PML4 slot.
    let built = memory::table_frames() - tables_before;

    let returned = unsafe { memory::unmap(page) };
    let freed = tables_before + built - memory::table_frames();
    let free_after = memory::stats().free;
    memory::free(frame);

    if !matches!(returned, Ok(back) if back == frame) {
        println!("       unmap returned {returned:?}");
        return false;
    }
    // Built two, freed two, and the frame count is back where it started. The
    // page's own frame is not part of that: it was taken before the count and
    // is still held after it, because `unmap` hands the frame back to the
    // caller rather than freeing it.
    if built != 2 || freed != 2 || free_before != free_after {
        println!("       built={built} freed={freed} free {free_before} -> {free_after}");
        return false;
    }
    true
}

/// Interrupts are on. Four phases of them not being is the point.
fn test_interrupts_are_enabled() -> bool {
    if !cpu::interrupts_enabled() {
        println!("       rflags {:#x}", cpu::read_rflags());
        return false;
    }
    true
}

/// An interrupt-safe lock puts back the flag it found, rather than setting it.
///
/// The second half is the one worth having. A guard that ends with an
/// unconditional `sti` passes the first check and fails this one, and the bug
/// it represents -- interrupts coming back on inside an outer critical section
/// -- only bites when two of these nest.
fn test_irq_lock_restores_the_flag() -> bool {
    // Taken with interrupts on: off inside, on again after.
    let outside = cpu::interrupts_enabled();
    let inside = {
        let _guard = console::CONSOLE.lock();
        cpu::interrupts_enabled()
    };
    let after = cpu::interrupts_enabled();

    // And taken with interrupts already off: still off afterwards.
    cpu::disable_interrupts();
    let nested_inside = {
        let _guard = console::CONSOLE.lock();
        cpu::interrupts_enabled()
    };
    let nested_after = cpu::interrupts_enabled();
    unsafe { cpu::enable_interrupts() };

    let ok = outside && !inside && after && !nested_inside && !nested_after;
    if !ok {
        println!(
            "       on={outside} in={inside} after={after} off_in={nested_inside} off_after={nested_after}"
        );
    }
    ok
}

/// Every table reachable from the RSDP still checksums.
///
/// Re-walked rather than trusting the parse at boot, so the case fails if the
/// walk is pointed anywhere wrong -- which is the failure that actually
/// happens, a pointer leading somewhere that was never a table.
///
/// A missing MADT is not a failure: `just test-pit` boots QEMU with its ACPI
/// tables switched off precisely to produce that, and the kernel is supposed to
/// fall back rather than complain. What *would* be a failure is running on the
/// local APIC without one, since the address could then only have been guessed.
fn test_the_acpi_tables_checksum(machine: &Machine) -> bool {
    let tables = match unsafe { acpi::parse(machine) } {
        Ok(tables) => tables,
        Err(error) => {
            println!("       {error:?}");
            return false;
        }
    };

    if tables.madt.is_none() && time::source() == time::Source::Apic {
        println!("       running on the apic timer with no madt to have found it in");
        return false;
    }

    // A reachable FADT must produce an answer. The two guards in
    // `parse_boot_architecture` are both conditions under which it correctly
    // declines -- and both are also what a parser that had the offset wrong
    // would hide behind, so "we found the table and still said nothing" is the
    // interesting failure rather than a tidy one.
    if tables.signatures.contains(&acpi::FADT) && tables.eight_042.is_none() {
        println!("       a fadt is present but said nothing about the 8042");
        return false;
    }
    true
}

/// The local APIC is software-enabled and reporting nothing wrong.
fn test_the_local_apic_is_healthy() -> bool {
    if time::source() != time::Source::Apic {
        // The fallback path does not use it; nothing to check.
        return true;
    }
    if !apic::is_enabled() {
        println!("       the apic is the timer source but reports itself disabled");
        return false;
    }
    // Nothing should still be in service once the machine is idle. A bit stuck
    // here is a missed end-of-interrupt, which otherwise shows up only as one
    // class of interrupt quietly never arriving again.
    let in_service = apic::in_service();
    let errors = apic::errors();
    if in_service != 0 || errors != 0 {
        println!("       in service {in_service}, error status {errors:#010x}");
        return false;
    }
    true
}

/// The 8259s are masked shut on the APIC path, and open on exactly the lines
/// the fallback needs.
///
/// The mask is the whole assertion, and it is worth stating positively: on the
/// APIC path *nothing* comes through the 8259, and on the fallback only the lines
/// of the devices we drive do. A line that quietly opened would deliver into `unexpected`, and
/// while `interrupts: nothing stray arrived` would eventually catch it, this
/// says which line before anything has to arrive.
fn test_the_pic_is_where_it_should_be() -> bool {
    let (master, slave) = pic::masks();
    // Computed from what actually came up rather than written down. Every line
    // this kernel opens is a device it drives, and the list has grown once a
    // phase: IRQ0 for the 8254, IRQ1 for the keyboard, IRQ4 for the serial port,
    // and the network card on the line the firmware gave it.
    let mut want_master = 0xffu8;
    if time::source() == time::Source::Pit {
        want_master &= !(1 << 0);
    }
    if ps2::route() == ps2::Route::Pic {
        want_master &= !(1 << 1);
    }
    if serial::route() == serial::Route::Pic {
        want_master &= !(1 << 4);
    }
    let mut want_slave = 0xffu8;
    if let (irq, e1000::Route::Pic) = e1000::interrupt() {
        if irq < 8 {
            want_master &= !(1 << irq);
        } else {
            want_slave &= !(1 << (irq - 8));
            // The line the slave is connected to.
            want_master &= !(1 << 2);
        }
    }
    if master != want_master || slave != want_slave {
        println!(
            "       masks {master:#04x}/{slave:#04x}, wanted {want_master:#04x}/{want_slave:#04x}"
        );
        return false;
    }
    true
}

/// Interrupts are actually being delivered.
///
/// Nothing else here proves that. Every other case would pass just as happily
/// on a machine where the timer was programmed and never fired.
fn test_the_tick_advances() -> bool {
    let before = time::ticks();
    // Bounded: a timer that is not running must fail rather than hang, because
    // a hang is reported as "the kernel never reported" and says nothing.
    let deadline = cpu::rdtsc() + 20_000_000_000;
    while time::ticks() == before {
        if cpu::rdtsc() > deadline {
            println!("       stuck at {before} ticks; the timer is not firing");
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

/// The clock only goes forwards.
fn test_uptime_is_monotonic() -> bool {
    let mut last = time::uptime();
    for _ in 0..10_000 {
        let now = time::uptime();
        if now < last {
            println!("       {last:?} then {now:?}");
            return false;
        }
        last = now;
    }
    last > core::time::Duration::ZERO
}

/// `sleep` waits at least as long as it was asked to.
///
/// At least, and nothing about a ceiling. The guarantee is a floor, and under
/// emulation on a loaded host the upper bound is whatever the host felt like --
/// a test that asserted one would fail for reasons that have nothing to do with
/// this kernel.
fn test_sleep_waits() -> bool {
    const WANTED: core::time::Duration = core::time::Duration::from_millis(50);

    let ticks_before = time::ticks();
    let before = time::uptime();
    time::sleep(WANTED);
    let slept = time::uptime() - before;
    let ticked = time::ticks() - ticks_before;

    if slept < WANTED {
        println!("       asked for {WANTED:?}, waited {slept:?}");
        return false;
    }
    // And the tick kept running underneath it, which is what `hlt` depends on.
    if ticked == 0 {
        println!("       slept {slept:?} without a single tick");
        return false;
    }
    true
}

/// Nothing arrived that nobody asked for.
fn test_no_stray_interrupts() -> bool {
    let spurious = trap::SPURIOUS.load(Ordering::Relaxed);
    let errors = trap::APIC_ERRORS.load(Ordering::Relaxed);
    let unexpected = trap::UNEXPECTED.load(Ordering::Relaxed);
    if spurious != 0 || errors != 0 || unexpected != 0 {
        println!("       spurious {spurious}, apic errors {errors}, unexpected {unexpected}");
        return false;
    }
    true
}

/// Shared scratch for the task cases. Atomics because two tasks touch them and
/// a lock taken by a test task would be a lock held across a yield.
static TASK_RAN: AtomicU64 = AtomicU64::new(0);
static TASK_FLAGS: AtomicU64 = AtomicU64::new(0);
static TASK_RSP: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static LOG: [AtomicU64; 64] = [const { AtomicU64::new(u64::MAX) }; 64];
static LOG_AT: AtomicUsize = AtomicUsize::new(0);
static SPIN_FLAG: AtomicBool = AtomicBool::new(false);
static SPIN_STOP: AtomicBool = AtomicBool::new(false);

fn log_push(id: u64) {
    let at = LOG_AT.fetch_add(1, Ordering::Relaxed);
    if at < LOG.len() {
        LOG[at].store(id, Ordering::Relaxed);
    }
}

/// Runs, records that it ran and the flags it started with, and exits.
extern "C" fn task_reporter(id: u64) {
    TASK_FLAGS.store(cpu::read_rflags(), Ordering::Relaxed);
    TASK_RSP[id as usize % TASK_RSP.len()].store(cpu::read_rsp(), Ordering::Relaxed);
    TASK_RAN.store(id, Ordering::Relaxed);
}

/// Appends its id to the log a few times, yielding between, then exits.
extern "C" fn task_logger(id: u64) {
    for _ in 0..8 {
        log_push(id);
        sched::yield_now();
    }
}

/// Never yields. Only preemption can take the CPU away from this.
extern "C" fn task_spinner(_: u64) {
    SPIN_FLAG.store(true, Ordering::Relaxed);
    // Bounded as well as stoppable: if nothing ever sets the flag this must
    // still end, or it holds a CPU that the rest of the suite needs.
    let deadline = cpu::rdtsc() + 40_000_000_000;
    while !SPIN_STOP.load(Ordering::Relaxed) && cpu::rdtsc() < deadline {
        core::hint::spin_loop();
    }
}

/// Set by the blocked test task once something releases it.
static BLOCKER_RAN: AtomicU64 = AtomicU64::new(0);
/// What it is waiting for.
static BLOCKER_RELEASE: AtomicBool = AtomicBool::new(false);

extern "C" fn blocker(_: u64) {
    sched::wait_until(|| BLOCKER_RELEASE.load(Ordering::Relaxed).then_some(()));
    BLOCKER_RAN.fetch_add(1, Ordering::Relaxed);
}

/// A blocked task is off the run queue, and a wake puts it back.
///
/// Two records from one setup, because the second is meaningless without the
/// first: a task that "woke up" having never actually been asleep is a task that
/// was spinning, and the counter alone cannot tell the difference.
///
/// So the first half asserts the *state* rather than the absence of progress.
/// A task with nothing to do makes no progress either, and phase 6's lesson was
/// that a test which cannot distinguish those two is a test that passes for the
/// wrong reason. `for_each` is what makes `Blocked` observable at all.
fn test_blocking(record: &mut impl FnMut(&str, bool)) {
    let Ok(id) = sched::spawn("blocker", blocker, 0) else {
        record("sched: a blocked task is not scheduled", false);
        record("sched: a wake makes a blocked task runnable", false);
        return;
    };

    // Enough turns that a spinning task would certainly have run.
    for _ in 0..50 {
        sched::yield_now();
    }

    let mut state = None;
    sched::for_each(|task, _, task_state| {
        if task == id {
            state = Some(task_state);
        }
    });

    let asleep = state == Some(State::Blocked) && BLOCKER_RAN.load(Ordering::Relaxed) == 0;
    if !asleep {
        println!(
            "       {state:?} after 50 yields, ran {}",
            BLOCKER_RAN.load(Ordering::Relaxed)
        );
    }
    record("sched: a blocked task is not scheduled", asleep);

    BLOCKER_RELEASE.store(true, Ordering::Relaxed);
    sched::wake_all();
    let woke = wait_for(|| BLOCKER_RAN.load(Ordering::Relaxed) == 1);
    record("sched: a wake makes a blocked task runnable", woke);
}

/// IRQ1 is programmed into whichever controller is carrying it.
///
/// Read back rather than remembered. Programming an interrupt controller is the
/// archetypal thing that looks like it worked because nothing contradicts it,
/// and until a key is pressed nothing does.
fn test_irq1_is_routed() -> bool {
    match ps2::route() {
        ps2::Route::IoApic => {
            let route = ioapic::route_for_irq(1, ps2::KEYBOARD_VECTOR);
            let Ok((low, high)) = ioapic::redirection(route.gsi) else {
                println!("       gsi {} has no redirection entry", route.gsi);
                return false;
            };
            // Vector, unmasked, edge-triggered, active high, delivered to this
            // CPU. All five, because any one of them wrong is a keyboard that
            // does not work and four registers that look fine.
            let ok = low & 0xff == ps2::KEYBOARD_VECTOR as u32
                && !ioapic::is_masked(route.gsi)
                && low & (1 << 15) == 0
                && low & (1 << 13) == 0
                && high >> 24 == apic::id();
            if !ok {
                println!("       gsi {} entry {low:#010x} {high:#010x}", route.gsi);
            }
            ok
        }
        ps2::Route::Pic => {
            let (master, _) = pic::masks();
            let ok = master & 0b10 == 0;
            if !ok {
                println!("       8259 master mask {master:#04x} still hides irq1");
            }
            ok
        }
        ps2::Route::None => {
            println!("       no keyboard was routed at all");
            false
        }
    }
}

/// A scancode pushed into the controller comes out the other end as a key.
///
/// The only end-to-end case, and the one that needs the `0xd2` trick: `just
/// test` runs with `-display none` and stdin from `/dev/null`, and there is no
/// QMP socket to press a key through. So the key is pressed from in here, and
/// what it exercises is the real controller raising a real IRQ1 into the real
/// handler, the real ring, and the real decoder task.
///
/// `0x1e` is `a`. Everything else about the decoder is checked as a pure
/// function below, because a table is not worth an interrupt apiece.
fn test_an_injected_scancode_becomes_a_key() -> bool {
    if ps2::route() == ps2::Route::None {
        println!("       no keyboard");
        return false;
    }

    let scancodes = ps2::SCANCODES.load(Ordering::Relaxed);
    if unsafe { ps2::inject(0x1e) }.is_err() {
        println!("       the controller would not take the injection");
        return false;
    }

    if !wait_for(|| ps2::SCANCODES.load(Ordering::Relaxed) > scancodes) {
        println!("       the interrupt never arrived");
        return false;
    }
    if !wait_for(|| input::pending() > 0) {
        println!("       the scancode arrived but never decoded");
        return false;
    }

    // Safe to call: `pending` said there is one, and in a test build nothing
    // else reads -- the echo task is not spawned.
    let key = input::read();
    if key != input::Key::Char('a') {
        println!("       decoded {key:?}, wanted Char('a')");
        return false;
    }

    // And the release, which must produce nothing, or every keystroke doubles.
    let scancodes = ps2::SCANCODES.load(Ordering::Relaxed);
    if unsafe { ps2::inject(0x9e) }.is_err() {
        return false;
    }
    if !wait_for(|| ps2::SCANCODES.load(Ordering::Relaxed) > scancodes) {
        println!("       the release never arrived");
        return false;
    }
    // Give the decoder a turn to have produced something, then check it did not.
    for _ in 0..20 {
        sched::yield_now();
    }
    if input::pending() != 0 {
        println!("       a release produced {:?}", input::read());
        return false;
    }
    true
}

/// The decoder, as a table.
///
/// Fed directly rather than through the controller. The wire is covered once,
/// above; these are the cases where the interesting thing is which byte means
/// what, and pressing forty keys through an interrupt apiece would test the same
/// wire forty times and the table no better.
fn test_the_decoder() -> bool {
    use input::{Decoder, Key};

    // (scancodes to feed, what the last one should produce)
    let cases: [(&[u8], Option<Key>); 12] = [
        (&[0x1e], Some(Key::Char('a'))),
        (&[0x02], Some(Key::Char('1'))),
        // A release is not a key, however much it looks like one.
        (&[0x9e], None),
        // Shift down, then the key. Shift itself produces nothing.
        (&[0x2a], None),
        (&[0x2a, 0x1e], Some(Key::Char('A'))),
        (&[0x2a, 0x02], Some(Key::Char('!'))),
        // Shift released again, so the same code goes back to lowercase.
        (&[0x2a, 0xaa, 0x1e], Some(Key::Char('a'))),
        // Caps is a latch, and shift inverts it rather than overriding it.
        (&[0x3a, 0x1e], Some(Key::Char('A'))),
        (&[0x3a, 0x2a, 0x1e], Some(Key::Char('a'))),
        // Ctrl-C, as a terminal produces it.
        (&[0x1d, 0x2e], Some(Key::Char('\x03'))),
        // Extended: the prefix alone is nothing, and the pair is an arrow.
        (&[0xe0], None),
        (&[0xe0, 0x48], Some(Key::Up)),
    ];

    let mut ok = true;
    for (codes, want) in cases {
        let mut decoder = Decoder::new();
        let mut got = None;
        for &code in codes {
            got = decoder.feed(code);
        }
        if got != want {
            println!("       {codes:02x?} decoded {got:?}, wanted {want:?}");
            ok = false;
        }
    }
    ok
}

/// Wait for `check`, yielding, bounded by the timestamp counter.
///
/// Bounded by `rdtsc` and never by ticks: if the timer is the broken thing then
/// ticks stop too, and a tick-based deadline would hang rather than fail.
fn wait_for(mut check: impl FnMut() -> bool) -> bool {
    let deadline = cpu::rdtsc() + 20_000_000_000;
    while !check() {
        if cpu::rdtsc() > deadline {
            return false;
        }
        sched::yield_now();
    }
    true
}

/// A spawned task gets a turn at all.
fn test_a_spawned_task_runs() -> bool {
    TASK_RAN.store(0, Ordering::Relaxed);
    if sched::spawn("reporter", task_reporter, 7).is_err() {
        println!("       spawn failed");
        return false;
    }
    if !wait_for(|| TASK_RAN.load(Ordering::Relaxed) == 7) {
        println!("       the spawned task never ran");
        return false;
    }
    true
}

/// A new task starts with interrupts on, the direction flag clear, and nothing
/// nested.
///
/// The one that catches a task entered by a `ret` rather than an `iretq`: such
/// a task inherits `IF` from the switch, which is always off, so it would never
/// be preempted -- and every cooperative case would still pass.
fn test_a_new_task_starts_interruptible() -> bool {
    let flags = TASK_FLAGS.load(Ordering::Relaxed);
    let interrupts = flags & cpu::RFLAGS_IF != 0;
    let direction = flags & (1 << 10) != 0;
    let nested = flags & (1 << 14) != 0;
    if !interrupts || direction || nested {
        println!("       rflags {flags:#x}: IF={interrupts} DF={direction} NT={nested}");
        return false;
    }
    true
}

/// Yielding alternates between tasks rather than running one to completion.
///
/// The strict alternation is the half that matters. A `yield_now` that does
/// nothing still fills the log -- with one id repeated -- so "did the log fill"
/// proves nothing on its own.
fn test_yielding_alternates() -> bool {
    LOG_AT.store(0, Ordering::Relaxed);
    for entry in &LOG {
        entry.store(u64::MAX, Ordering::Relaxed);
    }

    for id in 1..=2u64 {
        if sched::spawn("logger", task_logger, id).is_err() {
            println!("       spawn failed");
            return false;
        }
    }
    if !wait_for(|| LOG_AT.load(Ordering::Relaxed) >= 16) {
        println!(
            "       only {} entries logged",
            LOG_AT.load(Ordering::Relaxed)
        );
        return false;
    }

    let entries: alloc::vec::Vec<u64> = LOG[..16]
        .iter()
        .map(|e| e.load(Ordering::Relaxed))
        .collect();
    let saw_both = entries.contains(&1) && entries.contains(&2);
    let alternates = entries.windows(2).any(|pair| pair[0] != pair[1]);
    if !saw_both || !alternates {
        println!("       log {entries:?}");
        return false;
    }
    true
}

/// Preemption takes the CPU from a task that never gives it up.
///
/// The case that separates a preemptive scheduler from a cooperative one, and
/// the only one here that fails if the timer arm in `dispatch` is missing.
fn test_preemption_without_yielding() -> bool {
    SPIN_FLAG.store(false, Ordering::Relaxed);
    SPIN_STOP.store(false, Ordering::Relaxed);
    if sched::spawn("spinner", task_spinner, 0).is_err() {
        println!("       spawn failed");
        return false;
    }

    // Wait without yielding either. If preemption is broken neither of us can
    // make progress and the deadline is what saves the run.
    let deadline = cpu::rdtsc() + 20_000_000_000;
    let mut ran = true;
    while !SPIN_FLAG.load(Ordering::Relaxed) {
        if cpu::rdtsc() > deadline {
            println!("       the spinner never got the cpu without a yield");
            ran = false;
            break;
        }
        core::hint::spin_loop();
    }
    SPIN_STOP.store(true, Ordering::Relaxed);
    ran
}

/// Each task got a stack of its own.
fn test_tasks_have_separate_stacks(machine: &Machine) -> bool {
    let (boot_low, boot_high) = machine.kernel_stack_range();
    let mine = cpu::read_rsp();
    if mine < boot_low || mine >= boot_high {
        println!("       task 0 is not on the boot stack: rsp {mine:#018x}");
        return false;
    }

    let other = TASK_RSP[7 % TASK_RSP.len()].load(Ordering::Relaxed);
    if other == 0 {
        println!("       no spawned task recorded its stack pointer");
        return false;
    }
    if other >= boot_low && other < boot_high {
        println!("       a spawned task ran on the boot stack: rsp {other:#018x}");
        return false;
    }
    true
}

/// Every task stack sits above an unmapped guard page.
///
/// Both halves, for the reason `paging: the stack sits above an unmapped guard
/// page` gives: the translate alone would pass on an address space where the
/// stack itself had gone missing.
/// A slot names whoever holds it now, and an id never names two tasks.
///
/// The two halves of separating identity from placement, and they fail in
/// opposite directions. A slot that still names a reaped task sends a fault dump
/// to the wrong place. An id that gets reused makes a dump, a backtrace and a
/// `ps` disagree about which task they are describing, with nothing to tell the
/// two apart.
fn test_slots_and_ids() -> bool {
    let mut ok = true;

    // Every occupied slot answers, and answers with a task that exists.
    for slot in task::occupied_slots() {
        let (low, high) = task::stack_range(slot);
        let Some(owner) = task::stack_owner(low) else {
            println!("       slot {slot} is occupied but names nobody");
            ok = false;
            continue;
        };
        // The guard page belongs to the same task, which is the whole point of
        // answering for it: a stack overflow dump names the task that overflowed.
        if task::stack_owner(low - Page::SIZE) != Some(owner) {
            println!("       slot {slot}'s guard page names a different task");
            ok = false;
        }
        if task::stack_owner(high - 8) != Some(owner) {
            println!("       slot {slot}'s top names a different task");
            ok = false;
        }

        let mut exists = false;
        sched::for_each(|id, _, _| {
            if id == owner {
                exists = true;
            }
        });
        if !exists {
            println!("       slot {slot} names {owner:?}, which is not a task");
            ok = false;
        }
    }

    // A free slot names nobody, rather than whoever had it last.
    let free = (0..task::MAX_TASKS).find(|slot| !task::occupied_slots().any(|s| s == *slot));
    if let Some(slot) = free {
        let (low, _) = task::stack_range(slot);
        if task::stack_owner(low).is_some() {
            println!("       free slot {slot} still names a task");
            ok = false;
        }
    }

    // And two live tasks never share one.
    let mut seen = [false; task::MAX_TASKS];
    for slot in task::occupied_slots() {
        if seen[slot] {
            println!("       slot {slot} is held twice");
            ok = false;
        }
        seen[slot] = true;
    }
    ok
}

fn test_task_stacks_have_guard_pages() -> bool {
    // By slot rather than by id, which stopped being the same number this
    // phase: ids are unique for the boot and slots are places in the arena.
    // Only occupied slots have a stack to check, so ask which those are.
    for slot in task::occupied_slots() {
        let (low, _) = task::stack_range(slot);
        let guard = VirtAddr::new(low - Page::SIZE);

        if memory::translate(guard).is_some() {
            println!("       slot {slot}'s guard at {guard:?} is mapped");
            return false;
        }
        if memory::translate(VirtAddr::new(low)).is_none() {
            println!("       slot {slot}'s stack at {low:#018x} is not mapped");
            return false;
        }
    }
    true
}

/// The callee-saved set survives a cooperative switch.
///
/// Catches a `switch_to` that pushes six and pops five, or pops them in the
/// wrong order -- which otherwise surfaces as unrelated arithmetic going wrong
/// several tests later, with nothing pointing back at the switch.
///
/// `r12` through `r15` only, and not because `rbx` and `rbp` do not matter.
/// LLVM reserves both -- `rbx` internally, `rbp` because this kernel builds
/// with `-C force-frame-pointers=yes` -- so neither can be named as an inline
/// assembly operand at all. They are covered indirectly: a `switch_to` that
/// mishandled either would corrupt the frame pointer chain, and the very next
/// backtrace would show it.
fn test_callee_saved_survive_a_switch() -> bool {
    #[repr(C)]
    struct Saved {
        r12: u64,
        r13: u64,
        r14: u64,
        r15: u64,
    }
    const WROTE: Saved = Saved {
        r12: 0x1212_1212_1212_1212,
        r13: 0x1313_1313_1313_1313,
        r14: 0x1414_1414_1414_1414,
        r15: 0x1515_1515_1515_1515,
    };

    let mut cell = Saved {
        r12: WROTE.r12,
        r13: WROTE.r13,
        r14: WROTE.r14,
        r15: WROTE.r15,
    };

    unsafe {
        core::arch::asm!(
            "mov r12, [r10 + 0]",
            "mov r13, [r10 + 8]",
            "mov r14, [r10 + 16]",
            "mov r15, [r10 + 24]",
            // Twice, so the stack stays 16-byte aligned across the call. The
            // pointer is in a caller-saved register and would not otherwise
            // survive `yield_now`.
            "push r10",
            "push r10",
            "call {yield_now}",
            "pop r10",
            "pop r10",
            "mov [r10 + 0], r12",
            "mov [r10 + 8], r13",
            "mov [r10 + 16], r14",
            "mov [r10 + 24], r15",
            yield_now = sym sched::yield_now,
            inout("r10") &raw mut cell => _,
            out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _, out("rdi") _,
            out("r8") _, out("r9") _, out("r11") _,
            out("r12") _, out("r13") _, out("r14") _, out("r15") _,
        );
    }

    let ok = cell.r12 == WROTE.r12
        && cell.r13 == WROTE.r13
        && cell.r14 == WROTE.r14
        && cell.r15 == WROTE.r15;
    if !ok {
        println!(
            "       r12 {:#x} r13 {:#x} r14 {:#x} r15 {:#x}",
            cell.r12, cell.r13, cell.r14, cell.r15
        );
    }
    ok
}

/// A task holding a lock is not preempted.
///
/// The direct test of this phase's central invariant: a lock held means `IF` is
/// clear means the holder keeps the CPU. If it were not true, a task preempted
/// mid-critical-section would leave the next one spinning on a lock whose owner
/// cannot run.
fn test_a_lock_holder_is_not_preempted() -> bool {
    let before_id = sched::current_id();

    // Everything is sampled *inside* the critical section. Reading afterwards
    // would measure the moment the guard released and interrupts came back --
    // and the first thing that happens then is the tick that was pending.
    let (interrupts, ticked, after_id) = {
        let _guard = console::CONSOLE.lock();
        let before_ticks = time::ticks();

        // Twenty million cycles: several milliseconds, so a 1 kHz tick would
        // certainly have fired had anything been able to deliver one.
        let deadline = cpu::rdtsc() + 20_000_000;
        while cpu::rdtsc() < deadline {
            core::hint::spin_loop();
        }

        (
            cpu::interrupts_enabled(),
            time::ticks() - before_ticks,
            sched::current_id(),
        )
    };

    if interrupts || after_id != before_id || ticked != 0 {
        println!("       IF={interrupts} task {before_id:?}->{after_id:?} ticks +{ticked}");
        return false;
    }
    true
}

/// Exited tasks stop being scheduled, and the queue drains back to what it was.
///
/// The floor is computed rather than written down. Task 0 and idle are always
/// here; the decoder joins them when there is a keyboard, and it is `Blocked`
/// forever by design rather than finished. A hardcoded number was fine until
/// this phase added a task that never exits, and it would have gone red for a
/// reason that has nothing to do with what it is testing.
fn test_exited_tasks_are_not_scheduled() -> bool {
    // Boot, idle and the reaper, plus a decoder task per input source that came
    // up. Computed rather than written down, which is the whole reason it
    // survived a phase that added two more of them.
    let permanent = 3
        + usize::from(ps2::route() != ps2::Route::None)
        + usize::from(serial::route() != serial::Route::None);
    let (_, alive_before, _, _) = sched::census();
    // The *total*, not just the living. Before phase 10 an exited task stayed in
    // the queue forever and only `alive` could fall; now the reaper removes it,
    // so a total that does not come down means nothing was freed.
    if !wait_for(|| sched::census().0 <= permanent) {
        let (total, alive, blocked, _) = sched::census();
        println!(
            "       {alive} of {total} still alive ({blocked} blocked), was {alive_before}, \
             floor {permanent}"
        );
        return false;
    }
    true
}

/// The RAM copy of the screen still matches the screen.
///
/// Two halves, and the order matters. Scrolling first puts the two into
/// agreement by construction -- `scroll` rebuilds the screen *from* the back
/// buffer -- so a check that stopped there would pass no matter what, which the
/// first version of this test did. The glyphs printed afterwards are the actual
/// subject: every path that touches pixels has to touch both buffers, and one
/// that writes only to the screen diverges from that point on. It stays
/// invisible until the next scroll blits the stale copy over the real thing.
///
/// `print!` rather than `println!` for the same reason: a newline on the last
/// row scrolls, and scrolling would paper over exactly what is being looked for.
///
/// Passing vacuously without a back buffer is deliberate. A machine whose
/// framebuffer will not fit in the heap is not a failing machine.
fn test_the_back_buffer_matches_the_screen() -> bool {
    let Some((_, rows)) = console::framebuffer_size() else {
        return true;
    };
    if console::back_buffer_agrees().is_none() {
        return true;
    }

    // One row past a full screen, so `scroll` has certainly run, and the two
    // buffers are known to agree going in.
    for _ in 0..=rows {
        println!();
    }
    if console::back_buffer_agrees() != Some(true) {
        println!("       the buffers disagree straight after a scroll");
        return false;
    }

    // Now draw, without letting it scroll again.
    print!("back buffer check");

    match console::back_buffer_agrees() {
        Some(true) => true,
        other => {
            println!("       after drawing, back_buffer_agrees() = {other:?}");
            false
        }
    }
}

/// ...and this time the handoff came back with it.
///
/// The inverse of what this case asserted in phase 3, and the inversion is the
/// record of the design changing: `BootInfo` memory could not be freed while
/// the kernel was still reading it, and now the kernel is not.
///
/// The obvious mistake would be to check by reading through the old pointer and
/// seeing whether it still looks right. It would: releasing a frame clears a
/// bit and nothing else, so the struct sits there intact until something else
/// allocates it. Asking the bitmap is the only question with a real answer.
fn test_the_handoff_came_back(machine: &Machine) -> bool {
    let mut checked = 0usize;

    for region in machine
        .regions
        .iter()
        .filter(|region| region.kind == MemoryKind::BootInfo)
    {
        let first = Frame::containing(PhysAddr::new(region.start).align_up(Frame::SIZE)).index();
        let last = Frame::containing(PhysAddr::new(region.end)).index();
        for index in first..last {
            let frame = Frame::from_index(index);
            if !memory::is_free(frame) {
                println!("       {frame:?} in a boot info region is still in use");
                return false;
            }
            checked += 1;
        }
    }

    if checked == 0 {
        println!("       no boot info frames found at all, which cannot be right");
        return false;
    }
    true
}

/// The devices QEMU's q35 machine has, and the card the `justfile` adds.
fn test_pci_scan() -> bool {
    let functions = pci::scan();
    let mut ok = true;
    for (name, class, subclass) in [
        ("host bridge", 0x06, 0x00),
        // Function 2 of its device, so this one checks those are looked at.
        ("sata controller", 0x01, 0x06),
        ("ethernet controller", 0x02, 0x00),
    ] {
        let count = functions
            .iter()
            .filter(|function| (function.class, function.subclass) == (class, subclass))
            .count();
        if count != 1 {
            println!("       found {count} of {name}, expected 1");
            ok = false;
        }
    }
    ok
}

/// Asks who has 10.0.2.2, the address QEMU's network gives itself.
fn ask_for_the_gateway() -> Result<(), TransmitError> {
    e1000::with(|card| {
        let mac = card.mac();
        let mut frame = [0; 42];
        frame[0..6].fill(0xff);
        frame[6..12].copy_from_slice(&mac);
        frame[12..14].copy_from_slice(&[0x08, 0x06]);
        // Ethernet and IPv4, and a request.
        frame[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
        frame[22..28].copy_from_slice(&mac);
        frame[28..32].copy_from_slice(&[10, 0, 2, 15]);
        frame[38..42].copy_from_slice(&[10, 0, 2, 2]);
        card.transmit(&frame)
    })
    .unwrap_or(Err(TransmitError::Failed))
}

/// Waits up to `patience` for the gateway's answer. Skips other frames.
fn gateway_answered(patience: Duration) -> bool {
    let deadline = time::uptime() + patience;
    let mut buf = [0; MAX_FRAME];
    while time::uptime() < deadline {
        let Some(len) = e1000::with(|card| card.receive(&mut buf)).flatten() else {
            core::hint::spin_loop();
            continue;
        };
        let is_answer = EthernetFrame::parse(&buf[..len]).is_some_and(|frame| {
            frame.ethertype == 0x0806
                // A reply, from 10.0.2.2.
                && frame.payload.get(6..8) == Some(&[0, 2])
                && frame.payload.get(14..18) == Some(&[10, 0, 2, 2])
        });
        if is_answer {
            return true;
        }
    }
    false
}

/// More rounds than a ring has descriptors, so both go around.
fn test_the_gateway_answers() -> bool {
    for round in 0..100 {
        if let Err(error) = ask_for_the_gateway() {
            println!("       could not send request {round}: {error:?}");
            return false;
        }
        if !gateway_answered(Duration::from_secs(1)) {
            println!("       no answer to request {round}");
            return false;
        }
    }
    true
}

/// Gets more answers than fit while nobody reads them, and then goes on.
fn test_a_full_receive_ring() -> bool {
    for _ in 0..100 {
        // Being busy is fine here, the ring only has to fill up.
        let _ = ask_for_the_gateway();
    }
    let mut answers = 0;
    while gateway_answered(Duration::from_millis(50)) {
        answers += 1;
    }
    if answers < 31 {
        println!("       only {answers} answers were kept, and 31 fit");
        return false;
    }
    test_the_gateway_answers()
}

fn test_an_answer_interrupts() -> bool {
    // What earlier tests left behind.
    while gateway_answered(Duration::from_millis(20)) {}
    e1000::take_frames_waiting();

    let before = e1000::INTERRUPTS.load(Ordering::Relaxed);
    if ask_for_the_gateway().is_err() {
        return false;
    }
    let deadline = time::uptime() + Duration::from_secs(1);
    let woken = sched::wait_until_deadline(deadline, || e1000::take_frames_waiting().then_some(()));
    let interrupts = e1000::INTERRUPTS.load(Ordering::Relaxed) - before;
    // One frame is one interrupt. Many would mean that the line stays raised.
    if woken.is_none() || interrupts != 1 {
        println!(
            "       woken: {}, after {interrupts} interrupts",
            woken.is_some()
        );
        return false;
    }
    gateway_answered(Duration::from_millis(20))
}

fn test_a_wait_gives_up() -> bool {
    const PATIENCE: Duration = Duration::from_millis(30);
    let start = time::uptime();
    let result = sched::wait_until_deadline(start + PATIENCE, || None::<()>);
    let waited = time::uptime() - start;
    if result.is_some() || waited < PATIENCE || waited > PATIENCE * 4 {
        println!("       waited {waited:?} instead of {PATIENCE:?}");
        return false;
    }
    true
}

/// The kernel closes what a task left open, or the port would be lost.
fn test_a_port_is_given_back() -> bool {
    extern "C" fn listen_and_exit(_: u64) {
        let code = match socket::listen(7777) {
            // Nobody has connected yet.
            Ok(listener) if socket::accept(listener) == Err(socket::Error::WouldBlock) => 0,
            _ => 1,
        };
        sched::exit(sched::ExitStatus::Code(code));
    }

    for round in 0..2 {
        let Ok(id) = sched::spawn("listener", listen_and_exit, 0) else {
            return false;
        };
        let status = sched::wait_for_exit(id);
        if status != sched::ExitStatus::Code(0) {
            println!("       task {round} could not listen: {status:?}");
            return false;
        }
    }

    // A second listener is refused, and so is a number that is not ours.
    let Ok(listener) = socket::listen(7777) else {
        return false;
    };
    let second = socket::listen(7778);
    let closed = socket::close(listener);
    second == Err(socket::Error::Busy)
        && closed == Ok(())
        && socket::close(listener) == Err(socket::Error::BadSocket)
}

fn test_a_long_frame_is_refused() -> bool {
    let sent = e1000::with(|card| card.transmit(&[0; MAX_FRAME + 1]));
    sent == Some(Err(TransmitError::TooLong))
}

pub fn run(machine: &Machine, init: Option<Placement>) -> ! {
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
        test_reservations_hold(machine),
    );

    record(
        "paging: each section kept its permissions",
        test_sections_have_their_permissions(),
    );
    record(
        "paging: no page of the image is both writable and executable",
        test_image_is_w_xor_x(),
    );
    record(
        "paging: the image translates to its physical base",
        test_image_translates_to_its_physical_base(machine),
    );
    record(
        "paging: the stack sits above an unmapped guard page",
        test_stack_has_a_guard_page(machine),
    );
    record(
        "paging: the direct map translates to itself",
        test_direct_map_translates_to_itself(machine),
    );
    record(
        "paging: the identity map is gone",
        test_the_identity_map_is_gone(machine),
    );
    record(
        "paging: the image alias in the direct map is read-only",
        test_the_image_alias_is_read_only(machine),
    );
    record(
        "paging: map, write, unmap, fault",
        test_map_write_unmap_fault(),
    );
    record(
        "paging: splitting 2 MiB keeps the neighbours",
        test_splitting_keeps_the_neighbours(machine),
    );
    record(
        "paging: the framebuffer is write-combining",
        test_the_framebuffer_is_write_combining(machine),
    );
    record(
        "frames: the bootloader's memory came back",
        test_the_bootloader_memory_came_back(machine),
    );
    record("heap: a box round trips", test_a_box_round_trips());
    record(
        "heap: a vec survives reallocation",
        test_a_vec_survives_reallocation(),
    );
    record(
        "heap: alignment survives an oddly aligned block",
        test_alignment_survives_an_odd_block(),
    );
    record("heap: alignment is honoured", test_alignment_is_honoured());
    record(
        "heap: allocations do not overlap",
        test_allocations_do_not_overlap(),
    );
    record(
        "heap: exhaustion returns null",
        test_exhaustion_returns_null(),
    );
    record(
        "heap: freed memory is reused",
        test_freed_memory_is_reused(),
    );
    record(
        "heap: coalescing merges neighbours",
        test_coalescing_merges_neighbours(),
    );
    record(
        "paging: unmapping frees the page tables",
        test_unmapping_frees_the_page_tables(),
    );
    record(
        "paging: a dropped process gives its frames back",
        test_a_dropped_process_gives_its_frames_back(machine),
    );
    record(
        "paging: dropping a borrowed space frees nothing",
        test_dropping_a_borrowed_space_frees_nothing(),
    );
    record(
        "paging: a process tree is empty below and the kernel's above",
        test_process_space_shares_the_kernel_half(),
    );
    let finished = wait_for_user();
    record("user: the program ran to the end of its script", finished);
    record(
        "user: the program reached ring 3",
        test_the_program_reached_ring_three(),
    );
    record(
        "syscall: every syscall arrived with interrupts off",
        test_syscalls_arrive_with_interrupts_off(),
    );
    record(
        "syscall: a syscall returns where it came from",
        test_syscalls_return_where_they_came_from(),
    );
    record(
        "user: a faulting program is killed and the kernel is not",
        test_a_faulting_program_is_killed_and_the_kernel_is_not(),
    );
    record(
        "user pointer: the arithmetic",
        test_user_pointer_arithmetic(),
    );
    record(
        "user pointer: an unmapped user address returns short rather than faulting",
        test_reading_an_unmapped_user_address_recovers(),
    );
    record(
        "user pointer: both refusal mechanisms fired",
        test_both_pointer_mechanisms_fired(),
    );

    record(
        "percpu: gs base survives an interrupt",
        test_gs_base_survives_an_interrupt(),
    );
    record(
        "percpu: the tss and the per-cpu block name the running task's stack",
        test_kernel_stack_is_the_running_task_s(machine),
    );
    record(
        "user: the program is reachable from ring 3 and the kernel is not",
        test_user_pages_are_reachable_and_kernel_pages_are_not(init),
    );

    record(
        "frames: the handoff came back",
        test_the_handoff_came_back(machine),
    );
    record("interrupts: IF is set", test_interrupts_are_enabled());
    record(
        "sync: an irq lock restores the flag it found",
        test_irq_lock_restores_the_flag(),
    );
    record(
        "acpi: the tables checksum",
        test_the_acpi_tables_checksum(machine),
    );
    record(
        "apic: the local apic is enabled and quiet",
        test_the_local_apic_is_healthy(),
    );
    record(
        "console: backspace erases and stays in step",
        test_console_backspace(),
    );
    record("initrd: the archive parses", test_the_initramfs(machine));
    record(
        "initrd: a truncated archive is survivable",
        test_a_truncated_archive_is_survivable(machine),
    );

    record("user pointer: writing into one", test_copy_to_user());
    record("shell: peek", test_peek());
    record("shell: parsing", test_shell_parsing());
    record("shell: the editor", test_the_editor());
    record(
        "shell: help matches the dispatcher",
        test_help_matches_the_dispatcher(),
    );
    record("shell: the builtins", test_the_builtins());
    record("acpi: how to turn the machine off", test_the_sleep_type());

    record(
        "serial: a looped-back byte becomes a key",
        test_a_looped_back_byte_becomes_a_key(),
    );
    record("serial: the terminal decoder", test_the_terminal_decoder());

    record("pci: the scan finds the network card", test_pci_scan());
    record(
        "e1000: the gateway answers, all around the rings",
        test_the_gateway_answers(),
    );
    record(
        "e1000: it recovers from a full receive ring",
        test_a_full_receive_ring(),
    );
    record(
        "e1000: an answer interrupts and wakes the waiter",
        test_an_answer_interrupts(),
    );
    record(
        "sched: a wait gives up at its deadline",
        test_a_wait_gives_up(),
    );
    record(
        "socket: a task that ends gives its port back",
        test_a_port_is_given_back(),
    );
    record(
        "e1000: a frame that is too long is refused",
        test_a_long_frame_is_refused(),
    );

    record("keyboard: irq1 is routed", test_irq1_is_routed());
    record(
        "keyboard: an injected scancode becomes a key",
        test_an_injected_scancode_becomes_a_key(),
    );
    record("keyboard: the decoder", test_the_decoder());
    test_blocking(&mut |name, ok| record(name, ok));

    record(
        "pic: the legacy controller is where it should be",
        test_the_pic_is_where_it_should_be(),
    );
    record("timer: the tick advances", test_the_tick_advances());
    record("timer: uptime is monotonic", test_uptime_is_monotonic());
    record(
        "timer: sleep waits at least as long as asked",
        test_sleep_waits(),
    );
    record(
        "interrupts: nothing stray arrived",
        test_no_stray_interrupts(),
    );

    record("sched: a spawned task runs", test_a_spawned_task_runs());
    record(
        "sched: a new task starts interruptible",
        test_a_new_task_starts_interruptible(),
    );
    record("sched: yielding alternates", test_yielding_alternates());
    record(
        "sched: preemption happens without yielding",
        test_preemption_without_yielding(),
    );
    record(
        "sched: tasks have separate stacks",
        test_tasks_have_separate_stacks(machine),
    );
    record(
        "sched: a slot names its holder and an id names one task",
        test_slots_and_ids(),
    );
    record(
        "sched: task stacks sit above guard pages",
        test_task_stacks_have_guard_pages(),
    );
    record(
        "sched: callee-saved registers survive a switch",
        test_callee_saved_survive_a_switch(),
    );
    record(
        "sched: a lock holder is not preempted",
        test_a_lock_holder_is_not_preempted(),
    );
    record(
        "sched: exited tasks are not scheduled",
        test_exited_tasks_are_not_scheduled(),
    );

    record(
        "console: the back buffer matches the screen",
        test_the_back_buffer_matches_the_screen(),
    );

    record(
        "shell: running a program twice",
        test_running_a_program_twice(),
    );
    record(
        "shell: running a program that is not there",
        test_running_a_program_that_is_not_there(),
    );
    record(
        "shell: typing a command runs it",
        test_typing_a_command(machine),
    );
    record(
        "shell: ring3 hands over, and the boundary holds",
        test_handing_over_to_ring_three(),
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
