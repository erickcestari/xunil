//! xnuil: an x86-64 teaching kernel.
//!
//! Entered by our own UEFI bootloader, already in long mode, already in the
//! higher half, and already on page tables the bootloader built for us. Phase 0
//! proves that handoff worked and reports what we were given; the interrupt
//! tables, allocators and scheduler land on top of it.

#![no_std]
#![no_main]

mod arch;
mod console;
mod drivers;
mod sync;

use xnuil_boot_info::{BootInfo, MemoryKind, MemoryRegion};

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

    banner(serial_present);
    report_cpu();
    report_handoff(boot_info);
    report_memory(boot_info);

    println!();
    console::set_color(Color::YELLOW);
    println!("phase 0 complete: halting.");
    console::set_color(Color::WHITE);

    cpu::halt_forever();
}

fn banner(serial_present: bool) {
    console::set_color(Color::CYAN);
    println!();
    println!(
        "  xnuil {} -- x86-64, no_std, no dependencies",
        env!("CARGO_PKG_VERSION")
    );
    console::set_color(Color::WHITE);

    match console::framebuffer_size() {
        Some((columns, rows)) => println!("  console: {columns}x{rows} chars"),
        None => println!("  console: serial only"),
    }
    if console::has_serial() && !serial_present {
        println!("  warning: COM1 failed loopback; output may be going nowhere");
    }
}

fn report_cpu() {
    let mut buffer = [0u8; 48];
    println!();
    println!("cpu");
    if let Some(brand) = cpu::brand_string(&mut buffer) {
        println!("  {brand}");
    }
    println!(
        "  cr0 {:#018x}  cr3 {:#018x}  cr4 {:#018x}",
        cpu::read_cr0(),
        cpu::read_cr3(),
        cpu::read_cr4(),
    );
}

fn report_handoff(boot_info: &BootInfo) {
    println!();
    println!("handoff");
    println!("  direct map    {:#018x}", boot_info.physical_memory_offset);
    println!(
        "  kernel        {:#018x} -> phys {:#018x} ({} KiB)",
        boot_info.kernel_virt_base,
        boot_info.kernel_phys_base,
        boot_info.kernel_size / 1024,
    );
    println!("  stack top     {:#018x}", boot_info.kernel_stack_top);
    println!("  rsdp          {:#018x}", boot_info.rsdp_addr);
    println!("  system table  {:#018x}", boot_info.uefi_system_table);

    let fb = &boot_info.framebuffer;
    if fb.is_present() {
        println!(
            "  framebuffer   {:#018x} {}x{} stride {} ({} KiB)",
            fb.address,
            fb.width,
            fb.height,
            fb.stride,
            fb.size / 1024,
        );
        println!(
            "                r{}:{} g{}:{} b{}:{}",
            fb.red_shift, fb.red_size, fb.green_shift, fb.green_size, fb.blue_shift, fb.blue_size,
        );
    } else {
        println!("  framebuffer   none");
    }
}

fn report_memory(boot_info: &BootInfo) {
    let regions = unsafe { boot_info.regions() };

    println!();
    println!("memory map ({} regions)", regions.len());
    for region in regions {
        println!(
            "  {:#014x}-{:#014x} {:>9} {}",
            region.start,
            region.end,
            human_size(region.len()),
            region.kind.name(),
        );
    }

    println!();
    println!("totals");
    let mut usable = 0u64;
    for kind in ALL_KINDS {
        let total = total_of(regions, kind);
        if total == 0 {
            continue;
        }
        if kind == MemoryKind::Usable {
            usable = total;
        }
        println!("  {:>13} {:>9}", kind.name(), human_size(total));
    }

    console::set_color(Color::CYAN);
    println!("  {:>13} {:>9}", "free now", human_size(usable));
    console::set_color(Color::WHITE);
}

const ALL_KINDS: [MemoryKind; 10] = [
    MemoryKind::Usable,
    MemoryKind::Bootloader,
    MemoryKind::KernelAndStack,
    MemoryKind::PageTables,
    MemoryKind::Framebuffer,
    MemoryKind::AcpiReclaimable,
    MemoryKind::AcpiNvs,
    MemoryKind::UefiRuntime,
    MemoryKind::Reserved,
    MemoryKind::BadMemory,
];

fn total_of(regions: &[MemoryRegion], kind: MemoryKind) -> u64 {
    regions
        .iter()
        .filter(|region| region.kind == kind)
        .map(MemoryRegion::len)
        .sum()
}

/// Byte counts as `NNN unit`, written into a small fixed buffer.
///
/// Returns a `Display` rather than a `&str` because there is no allocator and
/// no sensible place to hang the storage; formatting on demand sidesteps both.
fn human_size(bytes: u64) -> impl core::fmt::Display {
    struct Human(u64);
    impl core::fmt::Display for Human {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
            let mut unit = 0;
            let mut scale = 1u64;
            while self.0 / scale >= 1024 && unit < UNITS.len() - 1 {
                scale *= 1024;
                unit += 1;
            }
            if unit == 0 {
                return write!(f, "{} B", self.0);
            }
            // One decimal place, in fixed point. Truncating to whole units
            // turns 1.9 GiB of RAM into "1 GiB", which reads like a bug in the
            // memory map rather than a rounding choice.
            let tenths = self.0 * 10 / scale;
            write!(f, "{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
        }
    }
    Human(bytes)
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    // Never take the console lock the normal way here: the panic may well have
    // happened while it was held, and hanging on it would lose the message.
    console::_print_panic(format_args!("\nxnuil PANIC: {info}\n"));
    cpu::halt_forever();
}
