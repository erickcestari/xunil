//! xnuil: an x86-64 teaching kernel.
//!
//! Entered by our own UEFI bootloader, already in long mode, already in the
//! higher half, and already on page tables the bootloader built for us. Phase 0
//! proved that handoff worked; phase 1 takes ownership of the descriptor tables
//! so a mistake produces a register dump instead of a reboot. Allocators and a
//! scheduler land on top of that.

#![no_std]
#![no_main]

mod arch;
mod backtrace;
mod console;
mod drivers;
mod report;
mod sync;

use xnuil_boot_info::BootInfo;

use arch::x86_64::cpu;
use console::framebuffer::Color;

/// Entry point. The bootloader `jmp`s here with a [`BootInfo`] in `rdi`, on a
/// stack whose next page down is deliberately unmapped.
#[unsafe(no_mangle)]
extern "sysv64" fn kmain(boot_info: &'static BootInfo) -> ! {
    // Interrupts are already off — the firmware handoff guarantees it — but
    // there is no IDT yet, so make the assumption explicit rather than inherited.
    cpu::disable_interrupts();

    let serial_present = console::init_serial();

    // Everything past this point trusts `boot_info`. This is the only place it
    // is checked, and the only place it can be.
    if let Err(error) = boot_info.validate() {
        println!("xnuil: refusing to boot, bad handoff: {error:?}");
        println!("       bootloader and kernel are out of step; rebuild both");
        cpu::halt_forever();
    }

    unsafe { console::init_framebuffer(boot_info.framebuffer) };

    // From here on a fault is reported rather than fatal to the machine.
    unsafe { arch::x86_64::init(boot_info) };

    report::boot(boot_info, serial_present, true);

    println!();
    console::set_color(Color::YELLOW);
    println!("phase 1 complete: halting.");
    console::set_color(Color::WHITE);

    cpu::halt_forever()
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    // Never take the console lock the normal way here: the panic may well have
    // happened while it was held, and hanging on it would lose the message.
    console::_print_panic(format_args!("\nxnuil PANIC: {info}\n"));
    backtrace::print_here();
    cpu::halt_forever()
}
