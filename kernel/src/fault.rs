//! Recovering from a fault at an instruction that expected one.
//!
//! Some memory the kernel touches is not the kernel's: a pointer handed over by
//! ring 3 can be unmapped, or read-only, or simply a lie. Validating it catches
//! the pointers that are wrong on their face, and cannot catch the ones that
//! are merely absent -- no amount of arithmetic tells you whether a legitimate
//! user address is mapped, and asking costs a page-table walk that the access
//! itself is about to do anyway.
//!
//! So the access happens, and if it faults the kernel resumes somewhere that
//! returns an error. Which instruction faulted is the key: an `asm!` block
//! marks the memory-touching instruction and the label to resume at, and the
//! assembler writes the pair into a table the linker collects.
//!
//! # Why the assembler and not a runtime slot
//!
//! `selftest`'s one-shot version stored the resume address in a global at run
//! time, with a comment explaining that a local label is only in scope within
//! the `asm!` block that defines it. That constraint is real, and
//! `.pushsection` satisfies it a better way: the entry is emitted *from inside
//! the block*, at assembly time, so the faulting instruction and its recovery
//! label cannot drift apart and nothing has to be armed first.

use crate::arch::x86_64::trap::TrapFrame;

/// A range of instructions that may fault, and where to continue instead.
///
/// A range rather than the single address Linux uses, because an entry here is
/// written by hand around a block rather than by a compiler plugin at one
/// instruction. Both call sites want it: `copy_from_user`'s loop faults at its
/// `mov` but sets up in the instructions either side, and the self-tests say
/// "this block should fault" without caring which instruction in it does.
///
/// The cost is that a range too wide would swallow an unrelated bug inside it.
/// Both users keep theirs to the instructions they actually mean.
#[repr(C)]
#[derive(Clone, Copy)]
struct Fixup {
    start: u64,
    end: u64,
    resume: u64,
}

const _: () = assert!(size_of::<Fixup>() == 24);

// Emitted by `.pushsection .exception_table` and bracketed by `kernel/linker.ld`.
unsafe extern "C" {
    static __ex_table_start: Fixup;
    static __ex_table_end: Fixup;
}

fn table() -> &'static [Fixup] {
    let start = &raw const __ex_table_start;
    let end = &raw const __ex_table_end;
    // Safety: the linker emits both symbols around one contiguous array, and
    // `start == end` when it is empty, which `from_raw_parts` accepts.
    let len = unsafe { end.offset_from(start) } as usize;
    unsafe { core::slice::from_raw_parts(start, len) }
}

/// Where to resume instead of `rip`, if `rip` is a marked instruction.
///
/// Linear and unsorted on purpose. The table lives in `.rodata` so it cannot be
/// sorted in place, there are a handful of entries, and this only runs when
/// something has already gone wrong -- a boot-time sort into a writable copy
/// would buy nothing measurable and cost an invariant.
fn resume_for(rip: u64) -> Option<u64> {
    table()
        .iter()
        .find(|entry| (entry.start..entry.end).contains(&rip))
        .map(|entry| entry.resume)
}

/// How many recovery sites the kernel has, for the boot report.
pub fn sites() -> usize {
    table().len()
}

/// Consulted by `trap::dispatch` before anything is reported.
///
/// Returns whether the fault was expected and `frame.rip` has been redirected.
pub fn recover(frame: &mut TrapFrame) -> bool {
    use crate::arch::x86_64::trap::{GENERAL_PROTECTION, PAGE_FAULT, STACK_SEGMENT};

    // Three vectors, deliberately, rather than "anything below 32".
    //
    // `#DF` is the one that matters by its absence: a double fault at a marked
    // instruction means the fault could not be *delivered* -- the stack is gone
    // -- and resuming there would run the recovery on a stack that does not
    // work. `#SS` is here because a non-canonical access through `rsp` is `#SS`
    // rather than `#GP`.
    if !matches!(
        frame.vector as usize,
        STACK_SEGMENT | GENERAL_PROTECTION | PAGE_FAULT
    ) {
        return false;
    }

    // A ring-3 `rip` can never equal a kernel fixup address, so this is
    // belt-and-braces -- and it is the check that stays correct on the day the
    // kernel has a lower-half mapping of its own again.
    if frame.cs & 3 != 0 {
        return false;
    }

    match resume_for(frame.rip) {
        Some(resume) => {
            frame.rip = resume;
            true
        }
        None => false,
    }
}
