//! State the kernel needs to find with no registers to spare.
//!
//! The syscall entry stub is handed a CPU in a peculiar position: `cs` and `rip`
//! have changed, and nothing else has. `rsp` still points into ring 3's stack,
//! every general-purpose register still holds ring 3's values, and there is
//! nowhere to put one in order to free it up. `swapgs` is the way out -- it
//! exchanges `GS.base` with `IA32_KERNEL_GS_BASE`, so one instruction turns
//! `gs:` into a pointer to this block without touching a register.
//!
//! # The convention
//!
//! While the kernel is running, `GS.base` points here and `IA32_KERNEL_GS_BASE`
//! holds whatever ring 3 chose. While ring 3 is running, they are the other way
//! round. Every transition in either direction flips them, which is what makes
//! the rule statable: **`GS.base` points at this block if and only if the CPU is
//! in ring 0.**
//!
//! # Why the entry paths test `cs` rather than asking
//!
//! `isr_common` and `trap_return` swap only when the saved `cs` has RPL 3. That
//! predicate is *not* the same question as "is `GS.base` currently the user's",
//! and it is worth being exact about the gap rather than assuming it away.
//!
//! There are two windows where they disagree. After `syscall` and before the
//! stub's `swapgs`, `cs` is ring 0 while `GS.base` is still ring 3's. After
//! `swapgs` and before the stack switch, `GS.base` is the kernel's while `rsp`
//! is still ring 3's. An interrupt landing in either one sees a ring-0 `cs`,
//! declines to swap, and runs the handler on the wrong base.
//!
//! `IA32_FMASK` clears `IF`, so no maskable interrupt can arrive there at all.
//! What remains is `NMI` and `#DF`, both of which have their own IST stacks --
//! so the *stack* half of the second window is closed by hardware, and what is
//! left is only that they would run with ring 3's `GS.base`.
//!
//! Which is harmless here for one reason, and it is a reason that has to be
//! maintained rather than assumed: **nothing reachable from `dispatch` reads
//! `gs:`**. The only `gs:` in this kernel is in the syscall stub. That is a
//! grep, and it is the invariant to check before adding a per-CPU read to
//! anything a handler can reach.
//!
//! The predicate does not have to be *right*, then. It has to be *symmetric*:
//! whatever `isr_common` decided on the way in, `trap_return` must decide the
//! same way on the way out, or the two bases end up swapped for good. Both test
//! the same byte of the same frame, so they cannot disagree.
//!
//! Machine check is a third vector that could land there. This kernel does not
//! handle `#MC` at all, and saying so is better than implying otherwise.

use core::mem::offset_of;

use crate::sync::Global;

use super::cpu;

/// Per-CPU state, addressed as `gs:[offset]` from the entry stubs.
///
/// `repr(C)` because the offsets below are compiled into assembly.
#[repr(C)]
pub struct PerCpu {
    /// Where the syscall stub parks ring 3's `rsp` while it switches stacks.
    ///
    /// Scratch, not state: written on entry, read three instructions later, and
    /// meaningless in between. It is here rather than in a register because on
    /// entry there is no register that is not already ring 3's.
    pub user_rsp: u64,
    /// Top of the running task's kernel stack.
    ///
    /// The same fact as the TSS's `rsp0`, which is why nothing writes one
    /// without the other -- see [`gdt::set_kernel_stack`](super::gdt::set_kernel_stack).
    /// Two copies exist because the two paths into the kernel read it
    /// differently: an interrupt has the CPU load `rsp0` from the TSS, and
    /// `syscall` loads nothing at all and leaves the stub to do it.
    pub kernel_rsp: u64,
}

/// Offsets the entry stubs use. Asserted rather than trusted, because a wrong
/// one here is a store through a pointer that is nearly right.
pub const USER_RSP: usize = 0;
pub const KERNEL_RSP: usize = 8;
const _: () = assert!(offset_of!(PerCpu, user_rsp) == USER_RSP);
const _: () = assert!(offset_of!(PerCpu, kernel_rsp) == KERNEL_RSP);

/// `GS.base` while the kernel is running.
pub const IA32_GS_BASE: u32 = 0xc000_0101;
/// `GS.base` while ring 3 is running, parked here in the meantime.
pub const IA32_KERNEL_GS_BASE: u32 = 0xc000_0102;

/// One CPU, so one block. `Global` for the same reason the GDT uses it: the
/// address is compiled into an MSR and hardware reads it thereafter, which no
/// lock can express.
static PER_CPU: Global<PerCpu> = Global::new(PerCpu {
    user_rsp: 0,
    kernel_rsp: 0,
});

/// Point `GS.base` at the block, and park a zero for ring 3.
///
/// # Safety
/// Must run *after* [`gdt::reload_segments`](super::gdt::reload_segments).
/// Writing a segment register zeroes its hidden base as a side effect, so the
/// order is not a preference: reloading GS after this would silently undo it,
/// and the symptom would be a syscall stub storing to `0x0`.
pub unsafe fn init() {
    unsafe {
        cpu::wrmsr(IA32_GS_BASE, PER_CPU.get() as u64);
        // Ring 3 has not chosen one, and will not be able to: `wrgsbase` needs
        // `CR4.FSGSBASE`, which this kernel leaves clear.
        cpu::wrmsr(IA32_KERNEL_GS_BASE, 0);
    }
}

/// The block, for kernel code that has no reason to go through `gs:`.
///
/// Reading the static directly rather than `mov rax, gs:[..]` is not a
/// shortcut -- it is the version that does not depend on `GS.base` being right,
/// which matters because one of the things worth checking is whether it is.
pub fn current() -> &'static PerCpu {
    unsafe { &*PER_CPU.get() }
}

/// Record the kernel stack the syscall stub should switch to.
///
/// Called only by [`gdt::set_kernel_stack`](super::gdt::set_kernel_stack), which
/// writes the TSS in the same breath. Keeping the two behind one caller is the
/// whole reason it is not public: they are one fact, and a kernel where they can
/// disagree has a bug that needs two tasks and a particular interleaving to
/// show itself.
pub(super) unsafe fn set_kernel_rsp(top: u64) {
    unsafe { (&raw mut (*PER_CPU.get()).kernel_rsp).write(top) };
}

/// What `GS.base` currently holds. For the self-tests and the fault reporter.
pub fn gs_base() -> u64 {
    unsafe { cpu::rdmsr(IA32_GS_BASE) }
}

/// The address the block is meant to be at.
pub fn expected_base() -> u64 {
    PER_CPU.get() as u64
}
