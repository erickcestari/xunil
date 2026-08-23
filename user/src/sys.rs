//! The other side of the system call boundary.
//!
//! `syscall` puts the return address in `rcx` and the flags in `r11`, so both
//! are destroyed by the instruction and must be listed as clobbered. The rest
//! of the convention is the ordinary System V one, with the number in `rax`,
//! which keeps this readable next to any reference on the subject.

pub const SYS_WRITE: u64 = 1;
pub const SYS_EXIT: u64 = 2;
pub const SYS_YIELD: u64 = 3;
pub const SYS_UPTIME: u64 = 4;
pub const SYS_REPORT: u64 = 5;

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
