//! Reading memory that ring 3 chose the address of.
//!
//! Two mechanisms, because there are two kinds of bad pointer and neither one
//! catches the other's.
//!
//! A pointer can be wrong on its face: in the kernel's half, or with a length
//! that runs off the end of the address space, or that overflows when added.
//! Arithmetic settles those, before anything is dereferenced, and [`validate`]
//! is that arithmetic.
//!
//! A pointer can also be perfectly legitimate and simply not mapped. No amount
//! of arithmetic decides that one -- the answer is in the page tables, and
//! asking costs a walk that the access itself is about to do anyway. So the
//! access happens, and when it faults the kernel resumes at an instruction that
//! returns an error. See [`crate::fault`].
//!
//! # Why the copy is written out by hand
//!
//! `copy_nonoverlapping` compiles to a call into `memcpy`, and `memcpy` is
//! ordinary compiled code with no entry in the exception table. A fault inside
//! it is a kernel fault at an address the table has never heard of, which is a
//! panic -- from a mechanism whose entire purpose was to avoid one. The loop
//! below is a byte at a time and slower than it has to be, and it is the
//! version where the faulting instruction is one the kernel named.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::layout;

/// One past the highest address ring 3 can own.
///
/// The boundary between the halves, which is also where canonical addressing
/// stops: `0x0000_8000_0000_0000` is the first address the CPU rejects outright.
/// A range ending exactly here is fine, because the last byte is one below it.
pub const USER_TOP: u64 = (layout::KERNEL_PML4_START as u64) << 39;

/// Pointers refused by arithmetic, and pointers that faulted when read.
///
/// Counted separately because they are the two mechanisms, and a test that
/// cannot tell them apart cannot tell whether both work. Reporting them rather
/// than distinguishing them in the return value keeps the ABI honest: as far as
/// ring 3 is concerned, both are one error.
pub static REFUSED: AtomicU64 = AtomicU64::new(0);
pub static FAULTED: AtomicU64 = AtomicU64::new(0);

/// Whether `[ptr, ptr + len)` lies entirely in the half ring 3 owns.
///
/// A pure function, and deliberately so: the interesting failures here are
/// arithmetic, and arithmetic can be tested without a program to be wrong.
///
/// `checked_add` is the one that matters. A length near `u64::MAX` against a
/// legitimate user pointer wraps to a small end address, and a wrapped compare
/// says the range is comfortably inside the user half -- while the copy walks
/// straight through the kernel. It is the cheapest possible bug to write and it
/// does not fault, it *works*.
pub fn validate(ptr: u64, len: u64) -> bool {
    match ptr.checked_add(len) {
        Some(end) => end <= USER_TOP,
        None => false,
    }
}

/// Copy up to `dst.len()` bytes from the user address `ptr`.
///
/// Returns how many arrived. Short means the copy faulted part-way, which is a
/// legitimate outcome rather than an error: the pointer was inside the user
/// half and some of it was mapped.
pub fn copy_from_user(dst: &mut [u8], ptr: u64) -> Option<usize> {
    if !validate(ptr, dst.len() as u64) {
        REFUSED.fetch_add(1, Ordering::Relaxed);
        return None;
    }

    let copied = unsafe { copy_in(dst.as_mut_ptr(), ptr, dst.len()) };
    if copied != dst.len() {
        FAULTED.fetch_add(1, Ordering::Relaxed);
    }
    Some(copied)
}

/// Copy `src` to the user address `ptr`.
///
/// The mirror of [`copy_from_user`], and the mirroring is not a copy-paste: the
/// exception-table entry has to move with the trust. There the covered
/// instruction is the *load*, because the store is into a kernel buffer the
/// caller owns; here it is the *store*, because the load is out of one. Cover
/// the wrong one and the code looks identical, recovers from a fault that is a
/// genuine kernel bug, and does not recover from the one it was written for.
pub fn copy_to_user(ptr: u64, src: &[u8]) -> Option<usize> {
    if !validate(ptr, src.len() as u64) {
        REFUSED.fetch_add(1, Ordering::Relaxed);
        return None;
    }

    let copied = unsafe { copy_out(ptr, src.as_ptr(), src.len()) };
    if copied != src.len() {
        FAULTED.fetch_add(1, Ordering::Relaxed);
    }
    Some(copied)
}

/// The loop the exception table covers. Returns bytes copied before any fault.
///
/// # Safety
/// `dst` must be writable for `len` bytes. `src` is not required to be anything
/// -- that is the point.
unsafe fn copy_in(dst: *mut u8, src: u64, len: usize) -> usize {
    let copied: usize;
    unsafe {
        core::arch::asm!(
            "xor {i}, {i}",
            "2:",
            "cmp {i}, {len}",
            "jae 3f",
            // Only this instruction is in the table. The store below is to
            // kernel memory the caller owns and cannot fault, and covering it
            // as well would mean a genuine kernel bug resuming quietly.
            "7:",
            "mov {byte}, byte ptr [{src} + {i}]",
            "8:",
            "mov byte ptr [{dst} + {i}], {byte}",
            "inc {i}",
            "jmp 2b",
            "3:",

            ".pushsection .exception_table, \"a\"",
            ".balign 8",
            ".quad 7b",
            ".quad 8b",
            // Resume at the loop exit, with `{i}` holding how far it got. The
            // count is the return value *and* the error signal, so nothing has
            // to be communicated out of the handler.
            ".quad 3b",
            ".popsection",

            i = out(reg) copied,
            len = in(reg) len,
            src = in(reg) src,
            dst = in(reg) dst,
            byte = out(reg_byte) _,
            options(nostack),
        );
    }
    copied
}

/// As [`copy_in`], writing instead of reading.
///
/// # Safety
/// `src` must be readable for `len` bytes. `dst` is not required to be
/// anything -- that is the point.
unsafe fn copy_out(dst: u64, src: *const u8, len: usize) -> usize {
    let copied: usize;
    unsafe {
        core::arch::asm!(
            "xor {i}, {i}",
            "2:",
            "cmp {i}, {len}",
            "jae 3f",
            "mov {byte}, byte ptr [{src} + {i}]",
            // The store is the covered instruction here, and only the store.
            // The load above is out of a kernel buffer this function was handed
            // and cannot fault; covering it too would let a genuine kernel bug
            // resume quietly.
            "7:",
            "mov byte ptr [{dst} + {i}], {byte}",
            "8:",
            "inc {i}",
            "jmp 2b",
            "3:",

            ".pushsection .exception_table, \"a\"",
            ".balign 8",
            ".quad 7b",
            ".quad 8b",
            ".quad 3b",
            ".popsection",

            i = out(reg) copied,
            len = in(reg) len,
            src = in(reg) src,
            dst = in(reg) dst,
            byte = out(reg_byte) _,
            options(nostack),
        );
    }
    copied
}
