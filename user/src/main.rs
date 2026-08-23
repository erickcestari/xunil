//! xnuil's first ring-3 program.
//!
//! It is deliberately one program rather than one for the demo and another for
//! the tests. The kernel records what it sees this do, and the self-tests
//! assert on those records -- so what the tests cover is the thing that
//! actually runs on a normal boot, rather than a rehearsal of it.
//!
//! It has no heap, no runtime, and no way to reach anything except through
//! `syscall`. That is the point of the phase.

#![no_std]
#![no_main]

mod sys;

/// The entry point the linker script names.
///
/// `extern "C"` and naked-adjacent: it is reached by an `iretq` out of a frame
/// the kernel built, not by a call, so there is no return address beneath it
/// and nothing to return to. Falling off the end would run whatever bytes
/// follow, which is why the last thing it does is `exit`.
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.start")]
pub extern "C" fn _start() -> ! {
    sys::write(b"hello from ring 3\n");

    // Report the privilege level we are actually at, so the kernel can check
    // rather than assume. Reading `cs` is the only way to know from here.
    let cs: u16;
    unsafe { core::arch::asm!("mov {0:x}, cs", out(reg) cs, options(nomem, nostack)) };
    sys::report(sys::REPORT_CS, cs as u64);

    // Hand the kernel a pointer into its own half and let it refuse. The
    // interesting outcome is that this returns at all.
    let refused = sys::write_at(0xffff_ffff_8000_0000, 16);
    sys::report(sys::REPORT_KERNEL_POINTER, refused as u64);

    // And one that is a legitimate user address but is not mapped. Validation
    // cannot catch this one; only the exception table can.
    let unmapped = sys::write_at(0x0000_0000_dead_0000, 16);
    sys::report(sys::REPORT_UNMAPPED_POINTER, unmapped as u64);

    // Give the CPU back on purpose, and come back. A ring-3 program that can
    // be scheduled is the other half of what phase 6 built.
    sys::yield_now();

    // And read the clock, which is the only syscall here that returns a value
    // worth having rather than a status.
    sys::report(sys::REPORT_UPTIME, sys::uptime() as u64);

    sys::write(b"ring 3 done\n");

    // And then do the one thing this program is not allowed to do, on purpose.
    // Not `exit`, because a clean exit is the easy half: the kernel surviving a
    // program that misbehaves is the claim phase 7 actually has to make, and a
    // claim that is never exercised is not a claim. The kernel reports the kill
    // and keeps running; nothing below this line executes.
    unsafe { (0xffff_ffff_8000_0000u64 as *mut u64).write_volatile(0) };

    sys::exit(0)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    sys::exit(101)
}
