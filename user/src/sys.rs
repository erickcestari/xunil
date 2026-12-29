//! The other side of the system call boundary.
//!
//! `syscall` puts the return address in `rcx` and the flags in `r11`, so both
//! are destroyed by the instruction and must be listed as clobbered. The rest
//! of the convention is the ordinary System V one, with the number in `rax`,
//! which keeps this readable next to any reference on the subject.
//
// Both binaries compile this module and each uses a subset -- `init` never
// reads the keyboard, `xsh` never reports to the self-tests -- so unused
// wrappers are the normal state rather than a sign of rot.
#![allow(dead_code)]

pub const SYS_WRITE: u64 = 1;
pub const SYS_EXIT: u64 = 2;
pub const SYS_YIELD: u64 = 3;
pub const SYS_UPTIME: u64 = 4;
pub const SYS_REPORT: u64 = 5;
pub const SYS_READ: u64 = 6;
pub const SYS_INFO: u64 = 7;
pub const SYS_PEEK: u64 = 8;
pub const SYS_CLEAR: u64 = 9;
pub const SYS_SPAWN: u64 = 10;
pub const SYS_WAIT: u64 = 11;
pub const SYS_LISTEN: u64 = 12;
pub const SYS_ACCEPT: u64 = 13;
pub const SYS_RECEIVE: u64 = 14;
pub const SYS_SEND: u64 = 15;
pub const SYS_CLOSE: u64 = 16;
pub const SYS_SELECT: u64 = 17;
pub const SYS_SHUTDOWN: u64 = 18;

/// Socket numbers are below this.
pub const MAX_SOCKETS: usize = 16;
/// The most one [`send`] takes.
pub const MAX_SEND: usize = 256;
/// Nothing to read or no room to write now. [`select`] waits for it.
pub const WOULD_BLOCK: i64 = -3;

pub const INFO_MEMORY: u64 = 0;
pub const INFO_TASK: u64 = 1;
pub const INFO_CLOCK: u64 = 2;

/// What a `report` call is about. The kernel records these so the self-tests
/// can assert on what ring 3 actually observed.
pub const REPORT_CS: u64 = 1;
pub const REPORT_KERNEL_POINTER: u64 = 2;
pub const REPORT_UNMAPPED_POINTER: u64 = 3;
pub const REPORT_UPTIME: u64 = 4;

/// # Safety
/// The kernel validates everything; the caller still has to mean it.
unsafe fn syscall3(number: u64, a: u64, b: u64, c: u64) -> i64 {
    let result: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number => result,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            // Destroyed by the instruction itself, not by the handler.
            lateout("rcx") _,
            lateout("r11") _,
            clobber_abi("sysv64"),
        );
    }
    result
}

/// Four arguments, and the fourth is in `r10`.
///
/// Not `rcx`, which is where the System V C ABI puts argument four: `syscall`
/// destroys `rcx` and `r11` as part of the instruction, so the kernel's ABI
/// substituted `r10` for it -- the same substitution Linux made for the same
/// reason. It has been documented since phase 7 and this is the first call with
/// enough arguments to have exercised it.
///
/// # Safety
/// As [`syscall3`].
unsafe fn syscall4(number: u64, a: u64, b: u64, c: u64, d: u64) -> i64 {
    let result: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number => result,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            in("r10") d,
            lateout("rcx") _,
            lateout("r11") _,
            clobber_abi("sysv64"),
        );
    }
    result
}

/// Block until a key is pressed. Returns it encoded; see `Key::decode`.
pub fn read() -> u32 {
    unsafe { syscall3(SYS_READ, 0, 0, 0) as u32 }
}

/// Ask for one record about the machine. Returns bytes written, or negative.
pub fn info(kind: u64, index: u64, out: &mut [u8]) -> i64 {
    unsafe {
        syscall4(
            SYS_INFO,
            kind,
            index,
            out.as_mut_ptr() as u64,
            out.len() as u64,
        )
    }
}

/// Start a program from the initramfs. Returns its task id, or negative.
pub fn spawn(name: &str) -> i64 {
    unsafe { syscall3(SYS_SPAWN, name.as_ptr() as u64, name.len() as u64, 0) }
}

/// Wait for a task. Returns its exit encoded; see `xnuil_shell::Exit::decode`.
pub fn wait(id: u64) -> i64 {
    unsafe { syscall3(SYS_WAIT, id, 0, 0) }
}

/// Accept connections on `port`. Returns the listening socket, or negative.
pub fn listen(port: u16) -> i64 {
    unsafe { syscall3(SYS_LISTEN, port.into(), 0, 0) }
}

/// Returns the socket of a new connection, or negative.
pub fn accept(listener: usize) -> i64 {
    unsafe { syscall3(SYS_ACCEPT, listener as u64, 0, 0) }
}

/// Returns how many bytes arrived, 0 if the peer closed, or negative.
pub fn receive(socket: usize, buf: &mut [u8]) -> i64 {
    unsafe {
        syscall3(
            SYS_RECEIVE,
            socket as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        )
    }
}

/// Queues all of `bytes`, or returns negative and queues nothing.
pub fn send(socket: usize, bytes: &[u8]) -> i64 {
    unsafe {
        syscall3(
            SYS_SEND,
            socket as u64,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
        )
    }
}

pub fn close(socket: usize) -> i64 {
    unsafe { syscall3(SYS_CLOSE, socket as u64, 0, 0) }
}

/// Sets of sockets, one bit for each.
pub struct Ready {
    pub read: u16,
    pub write: u16,
}

/// Wait until one of these sockets is ready. `None` if one of them is not ours.
pub fn select(read: u16, write: u16) -> Option<Ready> {
    let result = unsafe { syscall3(SYS_SELECT, read.into(), write.into(), 0) };
    (result >= 0).then_some(Ready {
        read: result as u16,
        write: (result >> 16) as u16,
    })
}

/// Turn the machine off. Returns only if that failed.
pub fn shutdown() -> i64 {
    unsafe { syscall3(SYS_SHUTDOWN, 0, 0, 0) }
}

/// Blank the console. Not an escape sequence: see `SYS_CLEAR` in the kernel.
pub fn clear() -> i64 {
    unsafe { syscall3(SYS_CLEAR, 0, 0, 0) }
}

/// Eight bytes at `address`, or `-2` if they are not ours to read.
pub fn peek(address: u64) -> i64 {
    unsafe { syscall3(SYS_PEEK, address, 0, 0) }
}

pub fn write(bytes: &[u8]) -> i64 {
    unsafe { syscall3(SYS_WRITE, bytes.as_ptr() as u64, bytes.len() as u64, 0) }
}

/// Ask the kernel to read `len` bytes from `address`, whatever is there.
///
/// The whole point is to be refused. Returns whatever the kernel said.
pub fn write_at(address: u64, len: u64) -> i64 {
    unsafe { syscall3(SYS_WRITE, address, len, 0) }
}

pub fn report(what: u64, value: u64) -> i64 {
    unsafe { syscall3(SYS_REPORT, what, value, 0) }
}

pub fn yield_now() -> i64 {
    unsafe { syscall3(SYS_YIELD, 0, 0, 0) }
}

pub fn uptime() -> i64 {
    unsafe { syscall3(SYS_UPTIME, 0, 0, 0) }
}

pub fn exit(code: u64) -> ! {
    unsafe { syscall3(SYS_EXIT, code, 0, 0) };
    // The kernel does not return from this one. If it ever did, stopping here
    // is better than running off the end of `_start`.
    loop {
        core::hint::spin_loop();
    }
}
