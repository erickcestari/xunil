//! Swapping one kernel stack for another.
//!
//! Six pushes, a store, a load, six pops and a `ret`. Everything else about a
//! task's state is already on its stack: the address `ret` jumps to, the call
//! chain beneath it, and -- if the task was preempted rather than yielding --
//! the `TrapFrame` waiting for an `iretq` that has not happened yet.
//!
//! # What is not saved, and why that is allowed
//!
//! Only `rbx`, `rbp` and `r12`-`r15`, the System V callee-saved set. The
//! caller-saved registers need no saving because [`switch_to`] is an ordinary
//! function call and the compiler has already spilled anything it cared about
//! across it.
//!
//! There is no floating-point or vector state at all. The kernel targets
//! `x86_64-unknown-none`, whose target spec is `+soft-float` with every SSE and
//! AVX feature disabled, so no xmm register is ever live and there is no
//! `fxsave` area to keep per task. Worth stating rather than assuming: it stops
//! being true the moment anything turns SSE on, and when it does, this file is
//! where the bug will be and it will look like arithmetic going wrong in an
//! unrelated task.
//!
//! Nor `rflags`. `DF` is guaranteed clear by the ABI at a call boundary, and
//! `IF` belongs to the scheduler's discipline rather than to this instruction
//! sequence -- restoring it here would put it back at precisely the wrong
//! instant, in the window between choosing a successor and standing on it.

use core::arch::naked_asm;

use crate::arch::x86_64::gdt;
use crate::arch::x86_64::trap::{TrapFrame, trap_return};

/// Save the current stack pointer through `save`, then continue on `load`.
///
/// Returns when something switches back, which may be much later and will be
/// from a different task's call to this same function.
///
/// # Safety
/// `save` must point at the `rsp` field of the task being left, and `load` must
/// be an `rsp` this function previously wrote, or one [`prepare`] built.
/// Switching to the stack you are already on is undefined: `load` is read
/// before `save` is written, so it would restore a continuation that has
/// already been consumed.
#[unsafe(naked)]
pub unsafe extern "C" fn switch_to(save: *mut u64, load: u64) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // rdi and rsi are the arguments and both are caller-saved, so they need
        // not survive for the side that resumes.
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        // Whatever the loaded stack holds here: the point one of these calls
        // returned to, or `trap_return` for a task that has never run.
        "ret",
    )
}

/// What `switch_to` pops before its `ret`, and what `prepare` writes.
///
/// A struct rather than a sequence of pushes so the layout is checked rather
/// than counted, and so a test can read the initial state back and assert it.
#[repr(C)]
struct Bootstrap {
    // Popped by `switch_to`, in its pop order.
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    rbx: u64,
    rbp: u64,
    /// Popped by `switch_to`'s `ret`.
    resume: u64,
    /// Popped by `trap_return`.
    frame: TrapFrame,
}

const _: () = assert!(size_of::<Bootstrap>() == 7 * 8 + size_of::<TrapFrame>());

/// `IF` set, and everything else at its default. Bit 1 is reserved and reads
/// as one.
const RFLAGS_INITIAL: u64 = 0x202;

/// Lay out a stack so that switching to it starts `entry(argument)`.
///
/// The task is entered by returning from an interrupt it never took. That
/// buys three things a trampoline ending in `sti` would not. `rflags` comes
/// from a literal, so `IF` set, `DF` clear, `NT` clear and `IOPL` zero are all
/// established by one instruction rather than inherited -- and `NT` set would
/// make `iretq` attempt a task switch and `#GP`. There is one interrupt-return
/// path in the kernel rather than two. And phase 7's first entry into ring 3 is
/// this same function with `cs` and `ss` changed.
///
/// # Safety
/// `top` must be one past the highest byte of a mapped, otherwise unused stack.
pub unsafe fn prepare(top: u64, entry: extern "C" fn(u64), argument: u64) -> u64 {
    let sp = (top - size_of::<Bootstrap>() as u64) & !0xf;

    let bootstrap = Bootstrap {
        r15: 0,
        r14: 0,
        r13: 0,
        r12: 0,
        rbx: 0,
        rbp: 0,
        resume: trap_return as *const () as u64,
        frame: TrapFrame {
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            r11: 0,
            r10: 0,
            r9: 0,
            r8: 0,
            // Zero so a backtrace stops at the root of the task rather than
            // wandering into whatever the stack was before it was a stack.
            rbp: 0,
            rdi: entry as *const () as u64,
            rsi: argument,
            rdx: 0,
            rcx: 0,
            rbx: 0,
            rax: 0,
            // `trap_return` discards both, but they have to be there: it does
            // `add rsp, 16` before the `iretq`.
            vector: 0,
            error_code: 0,
            rip: start as *const () as u64,
            cs: gdt::KERNEL_CODE as u64,
            rflags: RFLAGS_INITIAL,
            // `iretq` pops `rsp` even without a privilege change, so the task
            // begins at the top of its stack and the whole bootstrap frame
            // below is reclaimed the moment it is used. Eight bytes down and a
            // zero written there so `rsp % 16 == 8` at entry, which is what a
            // function not reached by a `call` expects.
            rsp: (top & !0xf) - 8,
            ss: gdt::KERNEL_DATA as u64,
        },
    };

    unsafe {
        core::ptr::write_volatile(sp as *mut Bootstrap, bootstrap);
        core::ptr::write_volatile(((top & !0xf) - 8) as *mut u64, 0);
    }
    sp
}

/// Lay out a stack so that switching to it drops straight into ring 3.
///
/// The same function as [`prepare`] with `cs`, `ss` and `rsp` changed, which is
/// what that one's doc comment predicted three phases ago. There is no
/// trampoline and no `start`: `iretq` is already a privilege-level change, so
/// the first instruction the task executes is the program's, in ring 3, with
/// nothing of the kernel's on its stack.
///
/// `| 3` on both selectors is load-bearing. DPL 3 in the descriptor says who is
/// *allowed* to use it; RPL 3 in the selector says who is *asking*. `iretq`
/// refuses to lower privilege into a segment whose RPL says ring 0, so a bare
/// `USER_CODE` here is a `#GP` on the very first transition, with an error code
/// naming a selector that looks perfectly correct.
///
/// # Safety
/// `top` must be one past the highest byte of a mapped, otherwise unused kernel
/// stack, and `user_rsp` must be mapped in the address space this task runs in.
pub unsafe fn prepare_user(top: u64, entry: u64, user_rsp: u64) -> u64 {
    let sp = (top - size_of::<Bootstrap>() as u64) & !0xf;

    let bootstrap = Bootstrap {
        r15: 0,
        r14: 0,
        r13: 0,
        r12: 0,
        rbx: 0,
        rbp: 0,
        resume: trap_return as *const () as u64,
        frame: TrapFrame {
            // Every register zeroed, which is a decision and not a default: a
            // non-zero one here is a word of kernel state handed to ring 3 on
            // its first instruction, and nothing downstream would report it.
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            r11: 0,
            r10: 0,
            r9: 0,
            r8: 0,
            rbp: 0,
            rdi: 0,
            rsi: 0,
            rdx: 0,
            rcx: 0,
            rbx: 0,
            rax: 0,
            vector: 0,
            error_code: 0,
            rip: entry,
            cs: (gdt::USER_CODE | 3) as u64,
            rflags: RFLAGS_INITIAL,
            rsp: user_rsp,
            ss: (gdt::USER_DATA | 3) as u64,
        },
    };

    unsafe { core::ptr::write_volatile(sp as *mut Bootstrap, bootstrap) };
    sp
}

/// Every task begins here, with its entry point in `rdi` and its argument in
/// `rsi`, put there by the frame [`prepare`] built.
extern "C" fn start(entry: extern "C" fn(u64), argument: u64) -> ! {
    entry(argument);
    // Falling off the end of a task is how it exits.
    crate::sched::exit(crate::sched::ExitStatus::Code(0))
}
