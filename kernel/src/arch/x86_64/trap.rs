//! Interrupt and exception entry.
//!
//! The CPU is inconsistent about what it pushes: ten vectors push an error code
//! and the other 246 do not, and there is no bit anywhere that says which
//! happened. So each stub pushes a dummy error code when the CPU did not, then
//! its own vector number. From that point on every vector looks identical and
//! there is exactly one dispatcher instead of two.
//!
//! Written as naked assembly rather than with `extern "x86-interrupt"`, for two
//! reasons: that ABI is still unstable after eight years, and it only exposes
//! `rip`/`cs`/`rflags`/`rsp`/`ss`, so a fault dump could not print `rax`. Saving
//! the full register set here also means phase 6 can preempt from a timer
//! interrupt without rewriting any of this.

use core::arch::naked_asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::backtrace;
use crate::{print, println};

use super::cpu;

pub const NMI: usize = 2;
pub const BREAKPOINT: usize = 3;
pub const DOUBLE_FAULT: usize = 8;
pub const STACK_SEGMENT: usize = 12;
pub const GENERAL_PROTECTION: usize = 13;
pub const PAGE_FAULT: usize = 14;

/// Number of `#BP` exceptions handled. The self-test reads this to prove a gate
/// was actually taken rather than the instruction being skipped somehow.
/// Set for as long as a fault is being reported, so a fault raised by the
/// reporter itself is recognisable as one. Never cleared: every path through
/// `report` ends in `halt`.
static REPORTING: AtomicBool = AtomicBool::new(false);

pub static BREAKPOINTS: AtomicU64 = AtomicU64::new(0);

/// Spurious interrupts the APIC has delivered. Should stay zero.
pub static SPURIOUS: AtomicU64 = AtomicU64::new(0);
/// Errors the APIC has reported through its error vector.
pub static APIC_ERRORS: AtomicU64 = AtomicU64::new(0);
/// Interrupts arriving on a vector nothing claims.
pub static UNEXPECTED: AtomicU64 = AtomicU64::new(0);
/// Ring-3 tasks ended by a fault rather than by asking.
pub static KILLED: AtomicU64 = AtomicU64::new(0);

/// One bit per vector, so an unclaimed vector is described once rather than
/// every time it arrives.
#[allow(clippy::declare_interior_mutable_const)]
const NOT_YET: AtomicBool = AtomicBool::new(false);
static REPORTED_UNEXPECTED: [AtomicBool; 256] = [NOT_YET; 256];

/// The vectors on which the CPU pushes an error code.
const fn pushes_error_code(vector: u64) -> bool {
    matches!(vector, 8 | 10 | 11 | 12 | 13 | 14 | 17 | 21 | 29 | 30)
}

/// Everything on the stack when `dispatch` is entered, in address order.
///
/// This *is* the stack, not a copy of it. Writing a field changes what `iretq`
/// restores -- which is how the fault-recovery hook redirects execution instead
/// of retrying the instruction that faulted.
#[repr(C)]
#[derive(Debug)]
pub struct TrapFrame {
    // Pushed by `isr_common`, in reverse order, so r15 ends up lowest.
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    // Pushed by the stub.
    pub vector: u64,
    pub error_code: u64,
    // Pushed by the CPU. In 64-bit mode `rsp` and `ss` are pushed even when the
    // privilege level does not change, unlike 32-bit protected mode.
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

#[unsafe(naked)]
unsafe extern "C" fn isr<const VECTOR: u64>() {
    naked_asm!(
        ".if {has_error} == 0",
        "push 0",
        ".endif",
        "push {vector}",
        "jmp {common}",
        has_error = const pushes_error_code(VECTOR) as u64,
        vector = const VECTOR,
        common = sym isr_common,
    )
}

#[unsafe(naked)]
unsafe extern "C" fn isr_common() {
    naked_asm!(
        // `[rsp + 24]` is the saved `cs`: the stub pushed a vector and an error
        // code, and the CPU pushed `rip` below `cs`. Testing its low two bits
        // for RPL 3 says the interrupted code was ring 3, and so that `GS.base`
        // is ring 3's and has to be swapped for the kernel's.
        //
        // `test` against a memory operand rather than through a scratch
        // register, because at this point in an interrupt there is no scratch
        // register: every one of them still holds the interrupted code's value
        // and `test_registers_preserved` is what would say so. Flags are
        // already being restored by `iretq`, so clobbering them is free.
        "test byte ptr [rsp + 24], 3",
        "jz 2f",
        "swapgs",
        "2:",
        "push rax",
        "push rbx",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push rbp",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // The System V ABI requires the direction flag to be clear on entry to
        // a function. An interrupt does not clear it, and if the interrupted
        // code had it set, every compiler-generated `rep movsb` in the handler
        // would run backwards.
        "cld",
        // rsp is the TrapFrame; pass it as the first argument.
        "mov rdi, rsp",
        "call {dispatch}",
        "jmp {trap_return}",
        dispatch = sym dispatch,
        trap_return = sym trap_return,
    )
}

/// Restore a [`TrapFrame`] and return from it.
///
/// Split out of `isr_common` rather than left inline, at the cost of one extra
/// jump per interrupt, because there is about to be a second caller: phase 6
/// gives a brand-new task a hand-built `TrapFrame` and starts it by returning
/// *from* that frame. Everything about a task's initial state -- its entry
/// point, its arguments, its stack, and the flags it starts with -- is then
/// data in a struct rather than instructions in a trampoline, and it comes up
/// through the same instructions every other interrupt returns through.
///
/// # Safety
/// `rsp` must point at a complete `TrapFrame`.
#[unsafe(naked)]
pub unsafe extern "C" fn trap_return() -> ! {
    naked_asm!(
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rbp",
        "pop rdi",
        "pop rsi",
        "pop rdx",
        "pop rcx",
        "pop rbx",
        "pop rax",
        // The mirror of the test in `isr_common`, at the same offset into the
        // same frame -- which is the entire argument for its correctness. The
        // predicate does not have to identify every case where `GS.base` is
        // ring 3's; it has to give the same answer on the way out that it gave
        // on the way in, or the two bases stay swapped. See `percpu`.
        "test byte ptr [rsp + 24], 3",
        "jz 3f",
        "swapgs",
        "3:",
        // Drop the vector and error code the stub pushed. `iretq` knows nothing
        // about them and would otherwise treat the vector as the return address.
        "add rsp, 16",
        "iretq",
    )
}

macro_rules! stubs {
    ($($vector:literal)*) => {
        [$(isr::<$vector>,)*]
    };
}

/// One entry point per vector. A single generic function covers all of them:
/// `VECTOR` is a `const` operand, and the `.if` in the stub is resolved by the
/// assembler, so vector 8 emits `push 8` while vector 0 emits `push 0; push 0`.
pub static STUBS: [unsafe extern "C" fn(); 256] = stubs![
      0   1   2   3   4   5   6   7   8   9  10  11  12  13  14  15
     16  17  18  19  20  21  22  23  24  25  26  27  28  29  30  31
     32  33  34  35  36  37  38  39  40  41  42  43  44  45  46  47
     48  49  50  51  52  53  54  55  56  57  58  59  60  61  62  63
     64  65  66  67  68  69  70  71  72  73  74  75  76  77  78  79
     80  81  82  83  84  85  86  87  88  89  90  91  92  93  94  95
     96  97  98  99 100 101 102 103 104 105 106 107 108 109 110 111
    112 113 114 115 116 117 118 119 120 121 122 123 124 125 126 127
    128 129 130 131 132 133 134 135 136 137 138 139 140 141 142 143
    144 145 146 147 148 149 150 151 152 153 154 155 156 157 158 159
    160 161 162 163 164 165 166 167 168 169 170 171 172 173 174 175
    176 177 178 179 180 181 182 183 184 185 186 187 188 189 190 191
    192 193 194 195 196 197 198 199 200 201 202 203 204 205 206 207
    208 209 210 211 212 213 214 215 216 217 218 219 220 221 222 223
    224 225 226 227 228 229 230 231 232 233 234 235 236 237 238 239
    240 241 242 243 244 245 246 247 248 249 250 251 252 253 254 255
];

/// Called by `isr_common` with the frame that is live on the stack.
extern "C" fn dispatch(frame: &mut TrapFrame) {
    // Fault recovery, consulted before anything prints -- because an expected
    // fault is not an error, and reporting it would be the bug.
    //
    // Unconditional, unlike the one-shot interception it replaces. `selftest`
    // armed a global before the faulting instruction and disarmed it after;
    // that works for a test harness and cannot work for `copy_from_user`, which
    // has no "before" to arm in -- the whole point is that any instruction in
    // the copy may fault, on any call, forever.
    #[cfg(feature = "selftest")]
    crate::selftest::observe(frame);

    if crate::fault::recover(frame) {
        return;
    }

    match frame.vector as usize {
        BREAKPOINT => {
            BREAKPOINTS.fetch_add(1, Ordering::Relaxed);
        }
        DOUBLE_FAULT => double_fault(frame),
        // A fault in ring 3 ends the program, not the machine. The first time
        // this kernel has had that distinction to make, and the reason it has
        // to: an unprivileged bad pointer must not be able to stop the CPU, or
        // every later phase runs at the mercy of whatever `init.elf` does.
        vector if vector < 32 && frame.cs & 3 == 3 => kill(frame),
        vector if vector < 32 => fatal(frame),

        vector if vector == super::apic::TIMER_VECTOR as usize => unsafe {
            // Acknowledge first, switch second, and never the other way round.
            // `switch_to` does not return for a whole scheduling round, so an
            // end-of-interrupt placed after it would simply never happen: the
            // in-service bit would stay set, the processor priority would stay
            // raised, and no further timer interrupt would be delivered.
            // Preemption would work exactly once and the next task would run
            // forever -- with `uptime` still advancing while `ticks` stood
            // still, which is the symptom phase 5 built two clocks to show.
            crate::time::on_tick();
            crate::sched::wake_expired();
            crate::sched::preempt();
        },

        vector if vector == crate::drivers::ps2::KEYBOARD_VECTOR as usize => unsafe {
            crate::drivers::ps2::on_interrupt()
        },

        vector if vector == crate::drivers::serial::SERIAL_VECTOR as usize => unsafe {
            crate::drivers::serial::on_interrupt()
        },

        // Not a constant: the firmware picks the card's line.
        vector if crate::drivers::e1000::vector() == Some(vector) => unsafe {
            crate::drivers::e1000::on_interrupt()
        },

        // A spurious interrupt sets no in-service bit and raises no priority,
        // so it must *not* be acknowledged: an end-of-interrupt here would
        // retire whatever real interrupt is in service instead.
        vector if vector == super::apic::SPURIOUS_VECTOR as usize => {
            SPURIOUS.fetch_add(1, Ordering::Relaxed);
        }

        vector if vector == super::apic::ERROR_VECTOR as usize => {
            APIC_ERRORS.fetch_add(1, Ordering::Relaxed);
            unsafe { super::apic::end_of_interrupt() };
        }

        vector => unexpected(vector),
    }
}

/// A vector nothing asked for.
///
/// Counted rather than printed every time. At 1 kHz a mistake that routes the
/// timer here would print a thousand lines a second, each one scrolling the
/// console with `IF` clear, and the machine would make no forward progress at
/// all -- a livelock that reads as "the tests hung" rather than as a wrong
/// vector. So it says so once and counts thereafter.
///
/// Deliberately no end-of-interrupt. Nothing here knows what delivered this,
/// and acknowledging the wrong controller is worse than acknowledging nothing.
fn unexpected(vector: usize) {
    UNEXPECTED.fetch_add(1, Ordering::Relaxed);
    if !REPORTED_UNEXPECTED[vector].swap(true, Ordering::Relaxed) {
        println!("xnuil: unexpected interrupt {vector}, ignoring (silenced)");
    }
}

fn double_fault(frame: &TrapFrame) -> ! {
    // A double fault is abort-class: the state that caused it is not
    // recoverable and `iretq` is not an option.
    #[cfg(feature = "selftest")]
    crate::selftest::double_fault_hook(frame);

    report(frame);
    if in_double_fault_stack(frame) {
        println!("  the interrupted stack was unusable; this ran on IST1");
    }
    halt()
}

/// End the ring-3 task that faulted, and carry on.
///
/// Reported in one line rather than through `report`, because this is a routine
/// event with a routine cause -- a program did something it was not allowed to
/// -- and the forty-line register dump is for faults the kernel is *not*
/// designed to survive. Burying those under these would be the wrong trade.
///
/// The first time this kernel has had a fault that is not fatal to the machine,
/// and it has to be: an unprivileged bad pointer that could stop the CPU would
/// leave every later phase running at the mercy of whatever `init.elf` does.
/// The self-test suite is the immediate case -- one bad user pointer would end
/// the run before the terminal `#DF` case ever got to go.
fn kill(frame: &TrapFrame) -> ! {
    KILLED.fetch_add(1, Ordering::Relaxed);
    print!(
        "  killed {:?}: {} at rip {:#018x}",
        crate::sched::current_id(),
        name(frame.vector),
        frame.rip,
    );
    if frame.vector as usize == PAGE_FAULT {
        print!(" touching {:#018x}", cpu::read_cr2());
    }
    println!();
    // Never returns, so `trap_return` is never reached and the frame this was
    // handed is abandoned along with the rest of the stack it sits on.
    crate::sched::exit(crate::sched::ExitStatus::Fault)
}

fn fatal(frame: &TrapFrame) -> ! {
    report(frame);
    halt()
}

fn halt() -> ! {
    #[cfg(feature = "selftest")]
    super::qemu::exit(super::qemu::EXIT_FAILURE);
    #[cfg(not(feature = "selftest"))]
    cpu::halt_forever()
}

fn in_double_fault_stack(frame: &TrapFrame) -> bool {
    let (low, high) = super::gdt::double_fault_stack_range();
    let handler_rsp = frame as *const TrapFrame as u64;
    (low..high).contains(&handler_rsp)
}

const EXCEPTIONS: [&str; 32] = [
    "#DE divide error",
    "#DB debug",
    "NMI",
    "#BP breakpoint",
    "#OF overflow",
    "#BR bound range exceeded",
    "#UD invalid opcode",
    "#NM device not available",
    "#DF double fault",
    "coprocessor segment overrun",
    "#TS invalid TSS",
    "#NP segment not present",
    "#SS stack-segment fault",
    "#GP general protection fault",
    "#PF page fault",
    "reserved (15)",
    "#MF x87 floating-point",
    "#AC alignment check",
    "#MC machine check",
    "#XM SIMD floating-point",
    "#VE virtualisation",
    "#CP control protection",
    "reserved (22)",
    "reserved (23)",
    "reserved (24)",
    "reserved (25)",
    "reserved (26)",
    "reserved (27)",
    "#HV hypervisor injection",
    "#VC VMM communication",
    "#SX security",
    "reserved (31)",
];

pub fn name(vector: u64) -> &'static str {
    EXCEPTIONS
        .get(vector as usize)
        .copied()
        .unwrap_or("interrupt")
}

/// Print everything known about a fault.
///
/// The error code is decoded rather than printed raw, because its bits are the
/// whole diagnosis: "write to a non-present page" and "read from a
/// present-but-protected page" are different bugs behind the same address.
///
/// Two things happen before a word is printed, both of them about the console
/// rather than the fault. It is taken by force, because whatever faulted may
/// have been holding it -- a fault inside a console write leaves it locked, and
/// then the reporter spins on it forever. And if this is a fault raised *while*
/// reporting a fault, the framebuffer is switched off: on this kernel that
/// means its mapping is what broke, and printing to it again is a recursion
/// that ends in a triple fault with nothing on the wire at all.
///
/// Neither mattered before this phase. The framebuffer is a mapping like any
/// other now, and a mapping is a thing that can go missing.
pub fn report(frame: &TrapFrame) {
    // A no-op when this was reached through an interrupt gate, which cleared
    // `IF` already -- and not one when it was reached from `panic`. Either way
    // every caller is on its way to `halt`, so there is nothing that wants
    // interrupts back.
    cpu::disable_interrupts();
    crate::console::seize();
    if REPORTING.swap(true, Ordering::Relaxed) {
        crate::console::disable_framebuffer();
    }
    println!();
    println!("=============== EXCEPTION ===============");
    println!(
        "{}   vector {}   error {:#018x}",
        name(frame.vector),
        frame.vector,
        frame.error_code,
    );
    // Which task, by arithmetic on the faulting stack pointer rather than by
    // asking the scheduler -- whose lock the faulting code might be holding.
    match crate::task::stack_owner(frame.rsp) {
        Some(owner) => println!(
            "  on {owner:?}'s stack, running {:?}",
            crate::sched::current_id()
        ),
        None => println!("  running {:?}", crate::sched::current_id()),
    }

    // Phase 7's diagnostic, and the reason it is worth four lines: a kernel
    // running on ring 3's `GS.base` looks completely normal in every other
    // field of this dump. If these two disagree, a `swapgs` was missed and
    // nothing else here will say so.
    let (base, expected) = (super::percpu::gs_base(), super::percpu::expected_base());
    if base == expected {
        println!("  gs base {base:#018x}");
    } else {
        println!("  gs base {base:#018x} SHOULD BE {expected:#018x} -- a swapgs was missed");
    }

    // Printed as a pair because they are one fact stored twice, and a
    // disagreement locates the bug precisely: `set_kernel_stack` writes both, so
    // if they differ, something else wrote one of them.
    let (rsp0, per_cpu) = (
        super::gdt::kernel_stack(),
        super::percpu::current().kernel_rsp,
    );
    if rsp0 == per_cpu {
        println!("  kernel rsp {rsp0:#018x}");
    } else {
        println!("  kernel rsp tss {rsp0:#018x} != per-cpu {per_cpu:#018x}");
    }

    match frame.vector as usize {
        PAGE_FAULT => {
            let code = frame.error_code;
            println!(
                "  {} {} {}{}",
                if code & (1 << 4) != 0 {
                    "instruction fetch from"
                } else if code & (1 << 1) != 0 {
                    "write to"
                } else {
                    "read from"
                },
                if code & 1 != 0 {
                    "a present but protected page"
                } else {
                    "a non-present page"
                },
                if code & (1 << 2) != 0 {
                    "in user mode"
                } else {
                    "in kernel mode"
                },
                if code & (1 << 3) != 0 {
                    ", reserved bit set in a page table entry"
                } else {
                    ""
                },
            );
            println!(
                "  cr2 {:#018x}   cr3 {:#018x}",
                cpu::read_cr2(),
                cpu::read_cr3()
            );
        }
        GENERAL_PROTECTION | 10 | 11 | 12 if frame.error_code != 0 => {
            let code = frame.error_code;
            println!(
                "  selector {:#06x} in the {}{}",
                (code >> 3) & 0x1fff,
                if code & (1 << 1) != 0 {
                    "IDT"
                } else if code & (1 << 2) != 0 {
                    "LDT"
                } else {
                    "GDT"
                },
                if code & 1 != 0 {
                    ", external event"
                } else {
                    ""
                },
            );
        }
        GENERAL_PROTECTION => {
            println!("  no selector; a non-canonical address or a privileged instruction");
        }
        _ => {}
    }

    println!(
        "  rip {:#018x}   cs {:#06x}   rflags {:#010x}",
        frame.rip, frame.cs, frame.rflags,
    );
    println!("  rsp {:#018x}   ss {:#06x}", frame.rsp, frame.ss,);
    println!(
        "  rax {:#018x}  rbx {:#018x}  rcx {:#018x}",
        frame.rax, frame.rbx, frame.rcx,
    );
    println!(
        "  rdx {:#018x}  rsi {:#018x}  rdi {:#018x}",
        frame.rdx, frame.rsi, frame.rdi,
    );
    println!(
        "  rbp {:#018x}  r8  {:#018x}  r9  {:#018x}",
        frame.rbp, frame.r8, frame.r9,
    );
    println!(
        "  r10 {:#018x}  r11 {:#018x}  r12 {:#018x}",
        frame.r10, frame.r11, frame.r12,
    );
    println!(
        "  r13 {:#018x}  r14 {:#018x}  r15 {:#018x}",
        frame.r13, frame.r14, frame.r15,
    );

    backtrace::print(frame.rip, frame.rbp);
}
