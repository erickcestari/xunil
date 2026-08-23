//! What the kernel prints about itself at boot.
//!
//! Kept out of `main.rs` because it is presentation, not policy, and because the
//! self-test build wants the same information in a shorter form: when a fault
//! test fails, `cr3` and the memory totals are exactly the context you need.

use core::sync::atomic::Ordering;

use xnuil_boot_info::{BootInfo, MemoryKind, MemoryRegion};

use crate::arch::x86_64::{cpu, trap};
use crate::console::{self, framebuffer::Color};
use crate::println;

/// Print everything known about the machine and the handoff.
///
/// `verbose` controls only the per-region memory map dump, which is forty lines
/// that the test build does not want but the totals below it still are.
pub fn boot(boot_info: &BootInfo, serial_present: bool, verbose: bool) {
    banner(serial_present);
    report_cpu();
    report_handoff(boot_info);
    report_memory(boot_info, verbose);
    report_tables();
}

/// Show that the descriptor tables are ours now, and prove the IDT works by
/// taking an exception on purpose: `int3` is the one exception that returns to
/// the instruction after itself with no recovery needed.
fn report_tables() {
    println!();
    println!("descriptor tables");
    println!(
        "  cs {:#06x}   ss {:#06x}   rflags {:#010x}",
        cpu::read_cs(),
        cpu::read_ss(),
        cpu::read_rflags(),
    );

    let before = trap::BREAKPOINTS.load(Ordering::Relaxed);
    unsafe { core::arch::asm!("int3", options(nomem, nostack)) };
    let after = trap::BREAKPOINTS.load(Ordering::Relaxed);
    println!("  idt 256 vectors; int3 taken and returned ({before} -> {after})");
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

fn report_memory(boot_info: &BootInfo, verbose: bool) {
    let regions = unsafe { boot_info.regions() };

    println!();
    println!("memory map ({} regions)", regions.len());
    if verbose {
        for region in regions {
            println!(
                "  {:#014x}-{:#014x} {:>9} {}",
                region.start,
                region.end,
                human_size(region.len()),
                region.kind.name(),
            );
        }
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
