//! The `syscall` instruction's side of the boundary.
//!
//! `syscall` is fast because it does almost nothing: it loads `cs` and `rip`
//! from MSRs, saves the old `rip` in `rcx` and the old `rflags` in `r11`, masks
//! `rflags`, and that is all. It does not switch stacks, it does not push
//! anything, and it does not disable interrupts. Everything an interrupt gate
//! would have done for free is left to the stub.
//!
//! # The frame is a [`TrapFrame`], deliberately
//!
//! The stub builds by hand exactly what the CPU would have pushed for an
//! interrupt, and returns through the same `trap_return` every interrupt
//! returns through. That costs a handful of pushes and an `iretq` instead of a
//! `sysretq`, and it buys three things.
//!
//! A syscall becomes preemptible with no further thought: the timer can fire
//! in the middle of one, and what it finds is a task with an ordinary frame on
//! an ordinary kernel stack. There is one return path in the kernel rather than
//! two, so the `swapgs` reasoning in [`percpu`](super::percpu) applies to both
//! without a second argument. And `sysretq` has a hazard `iretq` does not --
//! on Intel it `#GP`s in ring 0, on the *kernel* stack, if `rcx` is not
//! canonical when it executes, and `rcx` at that point is a value ring 3
//! chose. Guarding it correctly is more code than the `iretq` costs.
//!
//! # The ABI
//!
//! Number in `rax`, arguments in `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9`, result
//! in `rax`. That is the System V C ABI with one substitution: `rcx` is
//! argument four in a normal call, and `syscall` destroys it, so `r10` takes
//! its place. `r11` is destroyed too. Linux made the same substitution for the
//! same reason.

use core::arch::naked_asm;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::sched;
use crate::socket;
use crate::time;

use super::gdt;
use super::percpu;
use super::trap::{TrapFrame, trap_return};

/// The vector a syscall frame reports, for the fault dump and nothing else.
///
/// `0x80` for its history rather than for any effect: it is not an IDT gate
/// here, and nothing dispatches on it.
pub const SYSCALL_VECTOR: u64 = 0x80;

pub const SYS_WRITE: u64 = 1;
pub const SYS_EXIT: u64 = 2;
pub const SYS_YIELD: u64 = 3;
pub const SYS_UPTIME: u64 = 4;
pub const SYS_REPORT: u64 = 5;
/// Wait for a key and return it encoded. See `xnuil_shell::Key::encode`.
pub const SYS_READ: u64 = 6;
/// One record about the machine, written into a caller-supplied buffer.
pub const SYS_INFO: u64 = 7;
/// Eight bytes at an address, if ring 3 is allowed to have them.
pub const SYS_PEEK: u64 = 8;
/// Start a program from the initramfs. Returns its task id.
pub const SYS_SPAWN: u64 = 10;
/// Wait for a task to finish. Returns its exit, encoded.
pub const SYS_WAIT: u64 = 11;

/// Accept TCP connections on a port. Returns a socket; see [`crate::socket`].
pub const SYS_LISTEN: u64 = 12;
/// A socket for the next connection of a listening one.
pub const SYS_ACCEPT: u64 = 13;
/// Returns how many bytes arrived, or 0 if the peer closed.
pub const SYS_RECEIVE: u64 = 14;
pub const SYS_SEND: u64 = 15;
pub const SYS_CLOSE: u64 = 16;
/// Wait for any of the sockets in two sets, to read and to write. Returns the
/// ready ones, with the write set in bits 16 to 31.
pub const SYS_SELECT: u64 = 17;

/// Turn the machine off. Any program may. Returns only if that failed.
pub const SYS_SHUTDOWN: u64 = 18;

/// Longest program name a `SYS_SPAWN` will look at.
///
/// The initramfs holds member names of at most a hundred bytes, and nothing in
/// it is called anything like that long. The bound is here so the copy has a
/// stack buffer rather than a heap one.
const NAME_MAX: usize = 32;

/// Blank the console.
///
/// A call rather than an escape sequence, because the console is two devices
/// and only one of them speaks ANSI. `console::clear` blanks the framebuffer
/// *and* sends `\x1b[2J` down the wire; a program writing that sequence itself
/// reaches the terminal and draws six literal characters on the screen.
pub const SYS_CLEAR: u64 = 9;

/// What kind of record `SYS_INFO` should write.
pub const INFO_MEMORY: u64 = 0;
pub const INFO_TASK: u64 = 1;
pub const INFO_CLOCK: u64 = 2;

/// Returned for a number nothing implements. `-1` as a `u64`, which is what a
/// C-shaped userspace expects to test for.
pub const ENOSYS: u64 = u64::MAX;
/// Returned for a pointer the kernel would not or could not read.
///
/// One code for both mechanisms, deliberately. A pointer in the kernel's half
/// and a pointer that is merely unmapped are the same answer as far as ring 3
/// is concerned, and telling them apart would be telling it something about the
/// kernel's layout it has no business knowing. The kernel counts them
/// separately for itself; see [`crate::uaccess`].
pub const EFAULT: u64 = u64::MAX - 1;

/// Nothing to read or no room to write now.
pub const EWOULDBLOCK: u64 = u64::MAX - 2;
/// Not a socket of this task, or of the wrong kind.
pub const EBADSOCKET: u64 = u64::MAX - 3;
pub const EDISCONNECTED: u64 = u64::MAX - 4;
/// The port or every socket is taken.
pub const EBUSY: u64 = u64::MAX - 5;
pub const ENONETWORK: u64 = u64::MAX - 6;
pub const ETOOLONG: u64 = u64::MAX - 7;

/// Most a single `write` will move. Not a limit on what a program can print --
/// it can call again -- but a bound on how long one syscall holds the console
/// and on the kernel stack the copy sits in.
const WRITE_MAX: usize = 256;

/// `STAR[47:32]`: `syscall` loads `cs` from this and `ss` from this plus 8.
const SYSCALL_BASE: u16 = gdt::KERNEL_CODE;
/// `STAR[63:48]`: `sysret` would load `ss` from this plus 8 and `cs` from this
/// plus 16. Unused -- the kernel returns through `iretq` -- and programmed
/// correctly anyway, so that the GDT ordering it depends on stays checked.
const SYSRET_BASE: u16 = gdt::KERNEL_DATA;

// The adjacency the GDT was laid out for. Phase 1 put the user selectors in
// this order with a comment predicting this phase; these are that comment made
// enforceable, and they fire at compile time rather than as a `#GP` on the
// first transition.
const _: () = assert!(gdt::KERNEL_DATA == SYSCALL_BASE + 8);
const _: () = assert!(gdt::USER_DATA == SYSRET_BASE + 8);
const _: () = assert!(gdt::USER_CODE == SYSRET_BASE + 16);

/// Bits `syscall` clears in `rflags` on the way in.
///
/// `IF` is the one the roadmap singles out and the reason this register cannot
/// be left at zero. `syscall` does not disable interrupts by itself, so without
/// it an interrupt can be delivered after the privilege change and before the
/// stack switch -- in ring 0, on ring 3's stack, at an address ring 3 chose.
///
/// `DF` for the reason `isr_common` runs `cld`: System V requires it clear on
/// entry to a function, and every compiler-generated `rep movsb` in the kernel
/// would otherwise run backwards.
///
/// `NT` because a set `NT` makes the closing `iretq` attempt a task switch.
/// `TF` so ring 3 cannot single-step the kernel, which is also what closes the
/// `#DB`-in-the-swapgs-window hole without needing an IST for it. `AC` because
/// alignment checking left on would fault the kernel on accesses ring 3 has no
/// business influencing. `RF` because leaving it set suppresses the next
/// instruction breakpoint, which is state ring 3 should not carry across.
///
/// The arithmetic flags are cleared for determinism: nothing in the kernel
/// reads them on entry, and clearing costs nothing.
const FMASK: u64 = {
    const CARRY: u64 = 1;
    const PARITY: u64 = 1 << 2;
    const ADJUST: u64 = 1 << 4;
    const ZERO: u64 = 1 << 6;
    const SIGN: u64 = 1 << 7;
    const TRAP: u64 = 1 << 8;
    const INTERRUPT: u64 = 1 << 9;
    const DIRECTION: u64 = 1 << 10;
    const OVERFLOW: u64 = 1 << 11;
    const IOPL: u64 = 0b11 << 12;
    const NESTED_TASK: u64 = 1 << 14;
    const RESUME: u64 = 1 << 16;
    const ALIGNMENT_CHECK: u64 = 1 << 18;
    const IDENTIFICATION: u64 = 1 << 21;

    CARRY
        | PARITY
        | ADJUST
        | ZERO
        | SIGN
        | TRAP
        | INTERRUPT
        | DIRECTION
        | OVERFLOW
        | IOPL
        | NESTED_TASK
        | RESUME
        | ALIGNMENT_CHECK
        | IDENTIFICATION
};

// Which is Linux's value, arrived at independently. Worth asserting rather than
// noting: if the composition above ever drifts, this says so at compile time.
const _: () = assert!(FMASK == 0x0025_7fd5);

/// Turn `syscall` on. Returns whether the CPU has it.
///
/// # Safety
/// Needs the GDT and the per-CPU block already installed: the first `syscall`
/// after this loads `cs` from the GDT and `rsp` through `gs:`.
pub unsafe fn init() -> bool {
    if !super::cpu::has_syscall() {
        return false;
    }

    unsafe {
        super::cpu::wrmsr(
            super::cpu::IA32_STAR,
            ((SYSRET_BASE as u64) << 48) | ((SYSCALL_BASE as u64) << 32),
        );
        super::cpu::wrmsr(super::cpu::IA32_LSTAR, entry as *const () as u64);
        super::cpu::wrmsr(super::cpu::IA32_FMASK, FMASK);

        // Last, so that nothing can execute a `syscall` into a half-programmed
        // set of MSRs -- an `LSTAR` of zero would be a jump to a null pointer
        // in ring 0.
        let efer = super::cpu::rdmsr(super::cpu::IA32_EFER);
        super::cpu::wrmsr(super::cpu::IA32_EFER, efer | super::cpu::EFER_SCE);
    }
    true
}

/// Where `syscall` lands.
#[unsafe(naked)]
unsafe extern "C" fn entry() {
    naked_asm!(
        // No register is free here: every one of them still holds ring 3's
        // value. `swapgs` is the only way to reach anything without one.
        "swapgs",
        "mov gs:[{user_rsp}], rsp",
        "mov rsp, gs:[{kernel_rsp}]",

        // From here it is an ordinary kernel stack, and what goes on it is
        // byte-for-byte what the CPU pushes for an interrupt -- so the same
        // `trap_return` can undo it.
        "push {user_ss}",
        "push qword ptr gs:[{user_rsp}]",
        "push r11", // `syscall` put rflags here.
        "push {user_cs}",
        "push rcx", // ...and the return address here.
        "push 0",   // No error code, but `trap_return` does `add rsp, 16`.
        "push {vector}",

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

        // `FMASK` cleared `DF` already; this is here so the two entry paths
        // read the same and neither depends on the other's reasoning.
        "cld",
        "mov rdi, rsp",
        "call {dispatch}",
        "jmp {trap_return}",

        user_rsp = const percpu::USER_RSP,
        kernel_rsp = const percpu::KERNEL_RSP,
        // RPL 3 in the selector, not just DPL 3 in the descriptor. `iretq`
        // checks the requested privilege level of the `cs` it is handed and
        // `#GP`s if it is lower than the descriptor's, so a bare `0x20` here is
        // a general protection fault on the way *out* of the first syscall.
        user_cs = const (gdt::USER_CODE | 3) as u64,
        user_ss = const (gdt::USER_DATA | 3) as u64,
        vector = const SYSCALL_VECTOR,
        dispatch = sym dispatch,
        trap_return = sym trap_return,
    )
}

/// Syscalls served, and how many of them arrived with interrupts still on.
///
/// The second counter is what `IA32_FMASK` is for, checked rather than trusted.
/// A missing `IF` in that register is silent: everything works, until an
/// interrupt lands in the four instructions between the privilege change and
/// the stack switch, and is delivered in ring 0 on ring 3's stack. That needs
/// an interrupt inside a handful of instructions to reproduce, which means it
/// does not happen in testing -- it happens in the field. One `pushfq` per
/// syscall is a cheap price for it being impossible instead.
pub static SYSCALLS: AtomicU64 = AtomicU64::new(0);
pub static SYSCALLS_WITH_INTERRUPTS: AtomicU64 = AtomicU64::new(0);

/// Bytes a program wrote that the console would not show.
///
/// The only way to see this filter working, or failing. What it replaces never
/// reaches the screen, so a byte wrongly rejected is invisible in exactly the
/// place you would look for it -- which is how the ring-3 shell's backspace
/// spent a phase printing dots.
pub static WRITE_FILTERED: AtomicU64 = AtomicU64::new(0);

/// Called by the stub with the frame it just built. Writes the result to `rax`.
extern "C" fn dispatch(frame: &mut TrapFrame) {
    SYSCALLS.fetch_add(1, Ordering::Relaxed);
    // Read before anything below can change it -- `sched::yield_now` will.
    if super::cpu::interrupts_enabled() {
        SYSCALLS_WITH_INTERRUPTS.fetch_add(1, Ordering::Relaxed);
    }

    frame.rax = match frame.rax {
        SYS_WRITE => write(frame.rdi, frame.rsi),
        SYS_EXIT => sched::exit(sched::ExitStatus::Code(frame.rdi)),
        SYS_YIELD => {
            sched::yield_now();
            0
        }
        SYS_UPTIME => time::uptime().as_micros() as u64,
        SYS_REPORT => {
            report(frame.rdi, frame.rsi);
            0
        }
        // One key per call, rather than a buffer. A keypress is a human-speed
        // event and the shell wants them one at a time anyway, so a buffer
        // would be a `copy_to_user` and a length check bought with nothing.
        SYS_READ => crate::input::read().encode() as u64,
        // The fourth argument is in `r10`, not `rcx`. The ABI has said so since
        // phase 7 -- `syscall` destroys `rcx` -- and this is the first call with
        // enough arguments to find out.
        SYS_INFO => info(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_PEEK => peek(frame.rdi),
        SYS_CLEAR => {
            crate::console::clear();
            0
        }
        SYS_SPAWN => spawn(frame.rdi, frame.rsi),
        SYS_WAIT => wait(frame.rdi),
        SYS_LISTEN => match u16::try_from(frame.rdi) {
            Ok(port) => socket_result(socket::listen(port).map(|socket| socket as u64)),
            Err(_) => EBADSOCKET,
        },
        SYS_ACCEPT => socket_result(socket::accept(frame.rdi as usize).map(|socket| socket as u64)),
        SYS_RECEIVE => receive(frame.rdi as usize, frame.rsi, frame.rdx),
        SYS_SEND => send(frame.rdi as usize, frame.rsi, frame.rdx),
        SYS_CLOSE => socket_result(socket::close(frame.rdi as usize).map(|()| 0)),
        SYS_SELECT => select(frame.rdi, frame.rsi),
        SYS_SHUTDOWN => {
            crate::power::off();
            ENOSYS
        }
        _ => ENOSYS,
    };
}

/// Print `len` bytes from the user address `ptr`. Returns how many were printed.
///
/// Copied into the kernel before any of it is looked at, rather than printed
/// straight from the user pointer. Not for speed -- it is strictly more work --
/// but because the console holds a lock and formats as it goes, and a fault
/// part-way through that leaves the lock held and the framebuffer half-written.
/// The copy is the only part allowed to fault, and it does so with nothing held.
///
/// Non-printable bytes become `.`. `str::from_utf8` would be the alternative and
/// it rejects the whole buffer for one bad byte, which turns a program's typo
/// into silence.
fn write(ptr: u64, len: u64) -> u64 {
    let len = (len as usize).min(WRITE_MAX);
    let mut buffer = [0u8; WRITE_MAX];

    let Some(copied) = crate::uaccess::copy_from_user(&mut buffer[..len], ptr) else {
        return EFAULT;
    };
    if copied == 0 && len != 0 {
        return EFAULT;
    }

    for &byte in &buffer[..copied] {
        // Printable, plus the three control characters the console itself
        // understands. `\x08` is in the list because phase 9 taught the
        // framebuffer what a backspace is, and the ring-3 shell's editor has
        // been sending them into this filter and getting dots back ever since.
        //
        // `\x1b` is deliberately *not*. The console does not interpret escape
        // sequences, so passing one through would put it on the serial terminal
        // untouched and draw it literally on the framebuffer -- which is the
        // whole reason this filter exists. A program that wants the screen
        // blanked asks for that, through `SYS_CLEAR`.
        let known = matches!(byte, b'\n' | b'\t' | 0x08 | 0x20..=0x7e);
        if !known {
            WRITE_FILTERED.fetch_add(1, Ordering::Relaxed);
        }
        crate::print!("{}", if known { byte as char } else { '.' });
    }
    copied as u64
}

/// Write one record about the machine into a user buffer.
///
/// Returns how many bytes it wrote, or `ENOSYS` for a kind that does not exist
/// and `EFAULT` for a buffer that is not ring 3's to write to.
///
/// The reason `mem` and `ps` are the same code in both shells. Without it the
/// ring-3 one would be a reduced shell, and the interesting claim -- that the
/// same program does the same thing at either privilege level, reaching the
/// machine differently -- would not be true.
fn info(kind: u64, index: u64, ptr: u64, len: u64) -> u64 {
    use xnuil_shell::{ClockInfo, MemoryInfo, TaskInfo};

    fn write<T>(record: &T, ptr: u64, len: u64) -> u64 {
        let bytes = unsafe {
            core::slice::from_raw_parts((record as *const T).cast::<u8>(), size_of::<T>())
        };
        if (len as usize) < bytes.len() {
            return EFAULT;
        }
        match crate::uaccess::copy_to_user(ptr, bytes) {
            Some(written) if written == bytes.len() => written as u64,
            _ => EFAULT,
        }
    }

    match kind {
        INFO_MEMORY => {
            let frames = crate::memory::stats();
            let (used, size, live) = crate::heap::stats();
            write(
                &MemoryInfo {
                    frames_total: frames.total as u64,
                    frames_free: frames.free as u64,
                    heap_used: used as u64,
                    heap_size: size as u64,
                    heap_live: live as u64,
                    page_tables: crate::memory::table_frames() as u64,
                },
                ptr,
                len,
            )
        }
        INFO_TASK => match crate::shell::task_info(index as usize) {
            Some(task) => write::<TaskInfo>(&task, ptr, len),
            // Past the end of the table, which is how a caller finds the end.
            None => 0,
        },
        INFO_CLOCK => write(
            &ClockInfo {
                uptime_us: time::uptime().as_micros() as u64,
                ticks: time::ticks(),
                source: crate::shell::clock_source(),
            },
            ptr,
            len,
        ),
        _ => ENOSYS,
    }
}

/// Eight bytes at `address`, if they are ring 3's to read.
///
/// Everything this needs was built in phase 7. `copy_from_user` validates
/// against the user half and recovers through the exception table, so a kernel
/// address is refused by arithmetic and an unmapped user address returns short
/// -- and the shell survives either. The kernel-mode shell reading the same
/// address successfully is the whole demonstration.
fn peek(address: u64) -> u64 {
    let mut bytes = [0u8; 8];
    match crate::uaccess::copy_from_user(&mut bytes, address) {
        Some(8) => u64::from_le_bytes(bytes),
        _ => EFAULT,
    }
}

/// Start a program named by a user pointer.
///
/// The name is copied in and then compared, never borrowed: a `&str` pointing
/// into ring 3's memory is a string another thread can change between the
/// lookup and the load.
fn spawn(ptr: u64, len: u64) -> u64 {
    let len = len as usize;
    if len > NAME_MAX {
        return EFAULT;
    }
    let mut buffer = [0u8; NAME_MAX];
    let Some(copied) = crate::uaccess::copy_from_user(&mut buffer[..len], ptr) else {
        return EFAULT;
    };
    if copied != len {
        return EFAULT;
    }
    let Ok(name) = core::str::from_utf8(&buffer[..len]) else {
        return EFAULT;
    };

    // Ring 3 does not get the `Machine`, and does not need it: the initramfs is
    // a `&'static [u8]` the kernel already holds.
    match crate::shell::spawn_named(name) {
        Ok(id) => id.0,
        Err(_) => ENOSYS,
    }
}

/// Wait for a task and return how it went, encoded.
fn wait(id: u64) -> u64 {
    sched::wait_for_exit(crate::task::TaskId(id)).encode()
}

/// Receive up to `len` bytes into the user address `ptr`. If the address turns
/// out to be bad, the bytes are lost.
fn receive(socket: usize, ptr: u64, len: u64) -> u64 {
    let mut buffer = [0u8; WRITE_MAX];
    let len = (len as usize).min(WRITE_MAX);
    // With no room, 0 would say that the peer closed.
    if len == 0 {
        return EFAULT;
    }
    match socket::receive(socket, &mut buffer[..len]) {
        Ok(received) => match crate::uaccess::copy_to_user(ptr, &buffer[..received]) {
            Some(copied) if copied == received => received as u64,
            _ => EFAULT,
        },
        Err(error) => socket_result(Err(error)),
    }
}

fn send(socket: usize, ptr: u64, len: u64) -> u64 {
    let mut buffer = [0u8; socket::MAX_SEND];
    let Some(bytes) = buffer.get_mut(..len as usize) else {
        return ETOOLONG;
    };
    if crate::uaccess::copy_from_user(bytes, ptr) != Some(bytes.len()) {
        return EFAULT;
    }
    socket_result(socket::send(socket, bytes).map(|()| len))
}

fn select(read: u64, write: u64) -> u64 {
    let (Ok(read), Ok(write)) = (u16::try_from(read), u16::try_from(write)) else {
        return EBADSOCKET;
    };
    let ready = socket::select(socket::Set { read, write });
    socket_result(ready.map(|ready| u64::from(ready.read) | u64::from(ready.write) << 16))
}

fn socket_result(result: Result<u64, socket::Error>) -> u64 {
    match result {
        Ok(value) => value,
        Err(socket::Error::WouldBlock) => EWOULDBLOCK,
        Err(socket::Error::BadSocket) => EBADSOCKET,
        Err(socket::Error::Disconnected) => EDISCONNECTED,
        Err(socket::Error::Busy) => EBUSY,
        Err(socket::Error::NoNetwork) => ENONETWORK,
        Err(socket::Error::TooLong) => ETOOLONG,
    }
}

/// A number ring 3 wanted the kernel to see.
///
/// Not a general facility and not meant to become one: it exists because the
/// self-tests run in ring 0 and cannot observe ring 3 by being there. What they
/// can do is watch. Phase 9 replaces it with the syscalls a shell needs.
fn report(kind: u64, value: u64) {
    crate::report::from_user(kind, value);
}
