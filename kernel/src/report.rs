//! What the kernel prints about itself at boot.
//!
//! Kept out of `main.rs` because it is presentation, not policy, and because the
//! self-test build wants the same information in a shorter form: when a fault
//! test fails, `cr3` and the memory totals are exactly the context you need.

use core::sync::atomic::{AtomicU64, Ordering};

use xnuil_boot_info::{MemoryKind, MemoryRegion};

use crate::arch::x86_64::{cpu, syscall, trap};
use crate::console::{self, framebuffer::Color};
use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::acpi;
use crate::arch::x86_64::{apic, ioapic, pic};
use crate::drivers::{e1000, pci};
use crate::heap;
use crate::input;
use crate::layout;
use crate::machine::Machine;
use crate::memory::table::{Caching, Flags};
use crate::memory::{self, Frame, Page, VirtAddr};
use crate::sched;
use crate::time;
use crate::{print, println};
use xnuil_net::Device;

/// Print everything known about the machine and the handoff.
///
/// `verbose` controls only the per-region memory map dump, which is forty lines
/// that the test build does not want but the totals below it still are.
/// `reclaimed` is what `memory::reclaim` recovered, which the totals above it
/// cannot show: the region list still calls that memory `bootloader`.
pub fn boot(
    machine: &Machine,
    reclaimed: usize,
    handoff: usize,
    back_buffer: Option<u64>,
    verbose: bool,
) {
    banner(machine.serial_present, back_buffer);
    report_cpu();
    report_handoff(machine);
    report_memory(machine, verbose);
    report_frames(reclaimed, handoff);
    report_paging(machine);
    report_heap();
    report_acpi();
    report_pci();
    report_network();
    report_time();
    report_keyboard();
    report_tables();
}

/// What the address space actually looks like, read back out of the page tables
/// rather than assumed.
///
/// Reporting the mapping by walking it is the point: the numbers above come
/// from the handoff, and these come from `cr3`. When they disagree, one of them
/// is a bug, and until this existed there was no way to see which.
fn report_paging(machine: &Machine) {
    println!();
    println!("address space");
    println!(
        "  pml4          {:#018x} cr3 {:#018x} ({} table frames)",
        memory::kernel_root().start().as_u64(),
        cpu::read_cr3(),
        memory::table_frames(),
    );
    println!(
        "  features      nx {}  pat {}",
        yes_no(memory::table::nx_available()),
        yes_no(memory::table::pat_available()),
    );
    println!("  recovery      {} sites", crate::fault::sites());

    for section in layout::sections() {
        describe(section.name, section.start);
    }

    let (stack_low, _) = machine.kernel_stack_range();
    describe("stack", VirtAddr::new(stack_low));
    describe("guard", VirtAddr::new(stack_low - Page::SIZE));
    describe("direct map", VirtAddr::new(machine.physical_memory_offset));
    if machine.framebuffer.is_present() {
        describe("framebuffer", VirtAddr::new(machine.framebuffer.address));
    }
    // Physical zero is never mapped -- the allocator reserves it -- so ask about
    // the kernel's own physical base instead. Present here means the identity
    // map is still live.
    describe("identity", VirtAddr::new(machine.kernel_phys_base));
    // The kernel's own text, seen through the direct map. Read-only, or the
    // permissions on the mapping above it are decorative.
    describe(
        "image alias",
        VirtAddr::new(machine.physical_memory_offset + machine.kernel_phys_base),
    );

    report_round_trip();
}

fn describe(name: &str, addr: VirtAddr) {
    match memory::translate(addr) {
        Some(t) => println!("  {:<13} {:#018x} -> {:?}", name, addr.as_u64(), t),
        None => println!("  {:<13} {:#018x} unmapped", name, addr.as_u64()),
    }
}

/// Map a page, use it, and take it away again -- the same reason `report_frames`
/// allocates a frame and `report_tables` takes an `int3` on purpose. A boot that
/// prints a table of mappings should also have proved that making one works,
/// not merely that it can read the ones it was handed.
fn report_round_trip() {
    let Some(frame) = memory::alloc() else {
        println!("  round trip    FAILED: no free frames");
        return;
    };
    let page = Page::containing(layout::SCRATCH_BASE);
    const PATTERN: u64 = 0x7061_6769_6e67_2133;

    let mapped = unsafe { memory::map(page, frame, Flags::WRITABLE, Caching::WriteBack) };
    if let Err(error) = mapped {
        println!("  round trip    FAILED to map: {error:?}");
        memory::free(frame);
        return;
    }

    let ptr = page.start().as_u64() as *mut u64;
    let read_back = unsafe {
        core::ptr::write_volatile(ptr, PATTERN);
        core::ptr::read_volatile(ptr)
    };

    // Take the write permission away and read it back out of the tables. The
    // page stays readable, so this proves `protect` reached the entry without
    // needing a fault to prove it.
    let protected = unsafe { memory::protect(page, Flags::NONE, Caching::WriteBack) }.is_ok()
        && matches!(memory::translate(page.start()), Some(t) if !t.flags.contains(Flags::WRITABLE));

    // The scratch slot is empty apart from this one page, so unmapping it
    // should hand back the three tables that were built to reach it.
    let tables_before = memory::table_frames();
    let returned = unsafe { memory::unmap(page) };
    let tables_after = memory::table_frames();

    println!(
        "  round trip    {:#018x} -> {:?} wrote={} protected={} unmapped={}",
        page.start().as_u64(),
        frame,
        read_back == PATTERN,
        protected,
        matches!(returned, Ok(back) if back == frame),
    );
    println!(
        "  tables        {tables_before} -> {tables_after} across the unmap, {} freed",
        tables_before - tables_after,
    );
    memory::free(frame);
}

pub(crate) const fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// Show that the descriptor tables are ours now, and prove the IDT works by
/// taking an exception on purpose: `int3` is the one exception that returns to
/// the instruction after itself with no recovery needed.
/// What the firmware said about this machine's interrupt topology.
///
/// Printed in full even though this phase programs only the local APIC. The
/// I/O APICs and the source overrides are what phase 8 needs to route a
/// keyboard, and having them on screen from the phase that first read them
/// beats discovering three phases later that the parser never handled a case.
fn report_acpi() {
    println!();
    println!("acpi");
    let found = acpi::with(|tables| {
        println!("  revision      {}", tables.revision);
        print!("  tables        ");
        for signature in &tables.signatures {
            print!("{} ", core::str::from_utf8(signature).unwrap_or("????"));
        }
        println!();

        println!(
            "  8042          {}",
            match tables.eight_042 {
                Some(true) => "present, according to the fadt",
                Some(false) => "absent, according to the fadt",
                None => "not stated; no fadt, or one too old to say",
            }
        );

        match &tables.madt {
            Some(madt) => {
                println!(
                    "  local apic    {:#010x}   8259s present: {}",
                    madt.local_apic, madt.pcat_compat,
                );
                println!(
                    "  cpus          {} ({} enabled)",
                    madt.cpus.len(),
                    madt.cpus.iter().filter(|cpu| cpu.enabled).count(),
                );
                for cpu in &madt.cpus {
                    println!(
                        "    acpi id {}   apic id {}{}{}",
                        cpu.acpi_id,
                        cpu.apic_id,
                        if cpu.enabled { "" } else { "   disabled" },
                        if cpu.x2apic { "   x2apic" } else { "" },
                    );
                }
                for io_apic in &madt.io_apics {
                    println!(
                        "  io apic {}     {:#010x} covering gsi {}..",
                        io_apic.id, io_apic.address, io_apic.gsi_base,
                    );
                }
                for over in &madt.overrides {
                    println!(
                        "  override      irq {} -> gsi {} flags {:#06x}",
                        over.irq, over.gsi, over.flags,
                    );
                }
            }
            None => println!("  madt          absent"),
        }
    });

    if found.is_none() {
        println!("  none readable");
    }
}

fn report_pci() {
    println!();
    println!("pci");
    for function in pci::scan() {
        println!(
            "  {}       {:04x}:{:04x}  {}",
            function.address,
            function.vendor,
            function.device_id,
            function.class_name(),
        );
    }
}

fn report_network() {
    println!();
    println!("network");
    let found = e1000::with(|card| {
        let [a, b, c, d, e, f] = card.mac();
        println!("  card          e1000");
        println!("  mac           {a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{f:02x}");
        println!(
            "  link          {}",
            if card.is_link_up() { "up" } else { "down" }
        );
    });
    if found.is_none() {
        println!("  card          none");
        return;
    }
    let (irq, route) = e1000::interrupt();
    println!("  interrupt     irq {irq}, {}", route.name());
}

/// The clock, and how it was arrived at.
///
/// Prints both the tick count and the wall clock deliberately. They measure
/// different things and the gap between them is the diagnosis for a missed
/// end-of-interrupt: uptime keeps advancing while ticks stop.
/// Where IRQ1 goes, read back out of the controller rather than remembered.
///
/// Programming an interrupt controller is the archetypal thing that appears to
/// have worked because nothing contradicts it. The register is the only witness,
/// and printing it is what turns "we wrote a redirection entry" into "here is
/// the redirection entry".
fn report_keyboard() {
    use crate::drivers::ps2;

    println!();
    println!("keyboard");
    println!("  route         {}", ps2::route().name());

    match ps2::route() {
        ps2::Route::IoApic => {
            let (base, entries) = ioapic::coverage();
            println!("  io apic       gsi {base}..{}", base + entries);
            let route = ioapic::route_for_irq(1, ps2::KEYBOARD_VECTOR);
            match ioapic::redirection(route.gsi) {
                Ok((low, high)) => println!(
                    "  gsi {:<9} vector {:#04x}  {}  {}  {}  dest {}",
                    route.gsi,
                    low & 0xff,
                    if low & (1 << 15) != 0 {
                        "level"
                    } else {
                        "edge"
                    },
                    if low & (1 << 13) != 0 { "low" } else { "high" },
                    if ioapic::is_masked(route.gsi) {
                        "MASKED"
                    } else {
                        "unmasked"
                    },
                    high >> 24,
                ),
                Err(error) => println!("  gsi {:<9} unreadable ({error:?})", route.gsi),
            }
        }
        ps2::Route::Pic => {
            let (master, _) = pic::masks();
            println!(
                "  8259 master   masks {master:#04x}, irq1 {}",
                if master & 0b10 == 0 {
                    "unmasked"
                } else {
                    "MASKED"
                },
            );
        }
        ps2::Route::None => {}
    }

    println!(
        "  scancodes     {} seen, {} dropped, {} waiting to decode",
        ps2::SCANCODES.load(Ordering::Relaxed),
        ps2::DROPPED.load(Ordering::Relaxed),
        ps2::pending(),
    );
    println!(
        "  serial in     {}, {} bytes, {} dropped, {} waiting to decode",
        crate::drivers::serial::route().name(),
        crate::drivers::serial::BYTES.load(Ordering::Relaxed),
        crate::drivers::serial::DROPPED.load(Ordering::Relaxed),
        crate::drivers::serial::pending(),
    );
    println!(
        "  keys          {} decoded, {} dropped, {} waiting to be read",
        input::DECODED.load(Ordering::Relaxed),
        input::KEYS_DROPPED.load(Ordering::Relaxed),
        input::pending(),
    );
}

fn report_time() {
    let (apic_hz, tsc_hz) = time::frequencies();
    println!();
    println!("time");
    println!("  source        {}", time::source().name());
    if apic_hz != 0 {
        println!(
            "  apic timer    {} Hz (bus clock, measured against the pit)",
            apic_hz
        );
    }
    println!("  tsc           {} Hz", tsc_hz);
    println!("  tick          {} Hz, {} so far", time::HZ, time::ticks());
    println!("  uptime        {:?}", time::uptime());
}

/// Sleep briefly and say what happened.
///
/// The same idiom as the frame round trip and the `int3`: a boot that prints a
/// clock should have proved the clock rather than described it. Called after
/// interrupts are on, because before them there is nothing to prove.
pub fn clock_round_trip() {
    const NAP: core::time::Duration = core::time::Duration::from_millis(20);

    let before = time::uptime();
    let ticks_before = time::ticks();
    time::sleep(NAP);

    println!(
        "  round trip    slept {:?} for a requested {NAP:?}, {} ticks",
        time::uptime() - before,
        time::ticks() - ticks_before,
    );
}

/// The scheduler, and a switch performed on purpose to prove it works.
///
/// The same idiom as the frame round trip and the `int3`: a boot that prints a
/// scheduler should have proved that switching happens, not merely that a run
/// queue exists.
pub fn tasks() {
    let before = sched::census().3;
    let started = cpu::rdtsc();
    sched::yield_now();
    let cycles = cpu::rdtsc() - started;
    let (total, alive, blocked, switches) = sched::census();

    println!();
    println!("tasks");
    println!("  current       {:?}", sched::current_id());
    println!("  tasks         {total} total, {alive} alive, {blocked} blocked");
    // Slots rather than tasks, because they are now the thing that runs out.
    // `MAX_TASKS` used to bound how many could ever be spawned; it bounds how
    // many can exist at once, and this is the number that says how close it is.
    println!(
        "  stack slots   {} of {} in use, {} tasks reaped",
        crate::task::occupied_slots().count(),
        crate::task::MAX_TASKS,
        sched::REAPED.load(Ordering::Relaxed),
    );
    sched::for_each(|id, name, state| {
        println!("    {:?}  {name:<8} {state:?}", id);
    });
    println!(
        "  round trip    {} switches across one yield, {cycles} cycles",
        switches - before,
    );
    // Here rather than up with the other counters because up there they are
    // always zero: nothing has entered ring 3 yet. This runs after the spawn,
    // and the yield above is what gives the program a chance to run first.
    println!(
        "  syscalls      {} served, {} with interrupts on, {} killed by a fault",
        syscall::SYSCALLS.load(Ordering::Relaxed),
        syscall::SYSCALLS_WITH_INTERRUPTS.load(Ordering::Relaxed),
        trap::KILLED.load(Ordering::Relaxed),
    );
    println!(
        "  write filter  {} bytes a program wrote were not shown",
        syscall::WRITE_FILTERED.load(Ordering::Relaxed),
    );
    println!(
        "  user pointers {} refused by range, {} faulted while reading",
        crate::uaccess::REFUSED.load(Ordering::Relaxed),
        crate::uaccess::FAULTED.load(Ordering::Relaxed),
    );
}

fn report_tables() {
    println!();
    println!("descriptor tables");
    println!(
        "  cs {:#06x}   ss {:#06x}   rflags {:#010x}",
        cpu::read_cs(),
        cpu::read_ss(),
        cpu::read_rflags(),
    );

    if apic::is_enabled() {
        println!(
            "  local apic id {} version {:#04x}, in service {}, errors {:#010x}",
            apic::id(),
            apic::version(),
            apic::in_service(),
            apic::errors(),
        );
    } else {
        println!("  local apic    not in use");
    }

    println!(
        "  spurious {}   apic errors {}   unexpected {}",
        trap::SPURIOUS.load(Ordering::Relaxed),
        trap::APIC_ERRORS.load(Ordering::Relaxed),
        trap::UNEXPECTED.load(Ordering::Relaxed),
    );

    let (master, slave) = crate::arch::x86_64::pic::masks();
    println!(
        "  8259 remapped to {:#04x}/{:#04x}, masks {master:#04x}/{slave:#04x}",
        crate::arch::x86_64::pic::MASTER_BASE,
        crate::arch::x86_64::pic::SLAVE_BASE,
    );

    let before = trap::BREAKPOINTS.load(Ordering::Relaxed);
    unsafe { core::arch::asm!("int3", options(nomem, nostack)) };
    let after = trap::BREAKPOINTS.load(Ordering::Relaxed);
    println!("  idt 256 vectors; int3 taken and returned ({before} -> {after})");
}

fn banner(serial_present: bool, back_buffer: Option<u64>) {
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
    // Priming reads the whole framebuffer, which is the one direction the back
    // buffer exists to avoid, so the cycle count is the measurement rather than
    // a curiosity. `agrees` is the same idiom as the int3 and the frame round
    // trip: having printed that there is a back buffer, prove it tracks.
    match (back_buffer, console::back_buffer_agrees()) {
        (Some(cycles), agrees) => println!(
            "  back buffer: primed from the screen in {cycles} cycles, agrees={}",
            agrees.unwrap_or(false),
        ),
        (None, _) => println!("  back buffer: none"),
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

fn report_handoff(machine: &Machine) {
    println!();
    println!("handoff");
    println!(
        "  direct map    {:#018x} covering {:#x}",
        machine.physical_memory_offset, machine.max_phys,
    );
    println!(
        "  kernel        {:#018x} -> phys {:#018x} ({} KiB)",
        machine.kernel_virt_base,
        machine.kernel_phys_base,
        machine.kernel_size / 1024,
    );
    println!("  stack top     {:#018x}", machine.kernel_stack_top);
    println!("  rsdp          {:#018x}", machine.rsdp_addr);
    match machine.initrd.len() {
        0 => println!("  initrd        none"),
        len => {
            println!(
                "  initrd        {:#018x} ({len} bytes){}",
                machine.initrd.as_ptr() as u64,
                if crate::initrd::is_archive(machine.initrd) {
                    ""
                } else {
                    " -- not a ustar archive"
                },
            );
            // Listed rather than counted. The kernel looks members up by name,
            // so the names are the thing that can be wrong -- and a `tar` that
            // stored `target/x86_64-unknown-none/release/xnuil-init` instead of
            // `xnuil-init` produces an archive that parses perfectly and
            // contains nothing the kernel can find.
            for entry in crate::initrd::entries(machine.initrd) {
                println!(
                    "                {:<16} {:>9}",
                    entry.name,
                    human_size(entry.data.len() as u64),
                );
            }
        }
    }
    println!("  system table  {:#018x}", machine.uefi_system_table);

    let fb = &machine.framebuffer;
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

fn report_memory(machine: &Machine, verbose: bool) {
    let regions = &machine.regions;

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

/// What the frame allocator made of all that.
///
/// `free` lands a little under the `usable` total above: the difference is low
/// memory and the bitmap's own frames, and being able to check that subtraction
/// by eye is the point of printing both.
fn report_frames(reclaimed: usize, handoff: usize) {
    let stats = memory::stats();
    let (bitmap, bitmap_bytes) = memory::bitmap_location();

    println!();
    println!("frame allocator");
    println!(
        "  bitmap        {:#018x} {:>9} ({} frames)",
        bitmap.start().as_u64(),
        human_size(bitmap_bytes),
        bitmap_bytes / Frame::SIZE,
    );
    println!(
        "  frames        {} total, {} free, {} used",
        stats.total, stats.free, stats.used,
    );
    println!(
        "  covering      {:>9}, {:>9} allocatable",
        human_size(stats.total_bytes()),
        human_size(stats.free_bytes()),
    );
    console::set_color(Color::CYAN);
    println!(
        "  reclaimed     {:>9} from the bootloader and its page tables",
        human_size(reclaimed as u64 * Frame::SIZE),
    );
    println!(
        "                {:>9} from the handoff, once it was copied out",
        human_size(handoff as u64 * Frame::SIZE),
    );
    console::set_color(Color::WHITE);

    // Take a frame and give it back, the same way `report_tables` takes an
    // `int3` on purpose: a boot that prints these numbers should also have
    // proved that the thing behind them works, not just that it counted.
    match memory::alloc() {
        Some(frame) => {
            let zeroed = unsafe {
                core::slice::from_raw_parts(frame.start().as_mut_ptr::<u8>(), Frame::SIZE as usize)
            }
            .iter()
            .all(|&byte| byte == 0);
            let taken = !memory::is_free(frame);
            memory::free(frame);
            println!(
                "  round trip    {:#018x} taken={} zeroed={} returned={}",
                frame.start().as_u64(),
                taken,
                zeroed,
                memory::is_free(frame),
            );
        }
        None => println!("  round trip    FAILED: no free frames"),
    }
}

/// What the heap is and that it works.
///
/// Allocates on purpose, the same way `report_frames` takes a frame and
/// `report_tables` takes an `int3`: a boot that prints a heap should have
/// proved the heap, not just described it. A `Vec` rather than a `Box` because
/// growing one is what exercises `dealloc` -- every reallocation frees the
/// buffer it outgrew.
fn report_heap() {
    let (used_before, size, _) = heap::stats();

    let mut grown: Vec<u64> = Vec::new();
    for value in 0..1024u64 {
        grown.push(value * value);
    }
    let sane = grown.len() == 1024 && grown[1023] == 1023 * 1023;
    let boxed = Box::new(0x7061_6765_645f_696eu64);
    let boxed_addr = &*boxed as *const u64 as u64;

    let (used, _, live) = heap::stats();
    drop(grown);
    drop(boxed);

    println!();
    println!("heap");
    println!(
        "  region        {:#018x} {:>9}",
        layout::HEAP_BASE.as_u64(),
        human_size(size as u64),
    );
    println!(
        "  in use        {:>9} after a 1024-element vec and a box",
        human_size((used - used_before) as u64),
    );
    println!("  box at        {boxed_addr:#018x}   vec contents ok={sane}   live={live}");
}

const ALL_KINDS: [MemoryKind; 12] = [
    MemoryKind::Usable,
    MemoryKind::Bootloader,
    MemoryKind::BootInfo,
    MemoryKind::Initrd,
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
/// Returns a `Display` rather than a `String` even now that there is a heap:
/// the caller is always a `println!` that would drop it a line later, so an
/// allocation would exist only to be thrown away. Formatting on demand
/// sidesteps it.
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

/// What ring 3 has told the kernel, by kind.
///
/// The self-tests run in ring 0 as task 0, so they cannot test ring 3 by being
/// there. They test it by watching: `init.elf` performs a scripted sequence and
/// these are what it left behind.
///
/// Kinds are duplicated in `user/src/sys.rs` rather than shared through a
/// crate, and the duplication is checked rather than trusted -- a number that
/// disagreed would land in the wrong slot and the test that reads it would go
/// red. That is the same check a shared crate would give, without implying the
/// kernel and the program are built together, which is the thing phase 9 is
/// going to stop being true.
pub const REPORT_CS: u64 = 1;
pub const REPORT_KERNEL_POINTER: u64 = 2;
pub const REPORT_UNMAPPED_POINTER: u64 = 3;
pub const REPORT_UPTIME: u64 = 4;
pub const REPORT_KINDS: usize = 5;

#[allow(clippy::declare_interior_mutable_const)]
const UNREPORTED: AtomicU64 = AtomicU64::new(0);
static FROM_USER: [AtomicU64; REPORT_KINDS] = [UNREPORTED; REPORT_KINDS];

/// One bit per kind that has been reported at least once.
///
/// A separate bitmask rather than a sentinel in the value, because there is no
/// value left to spare: ring 3 reports syscall return codes, and an error is
/// `-1`, which is `u64::MAX`. Storing "value plus one" makes exactly that case
/// indistinguishable from silence -- and it is the case the pointer tests are
/// about.
static SEEN: AtomicU64 = AtomicU64::new(0);

/// Record something ring 3 asked the kernel to see, and say so.
///
/// Printed as well as stored because a normal boot has no self-tests to read
/// the store, and "the program ran" is otherwise only visible as a task that
/// has quietly become `Exited`.
pub fn from_user(kind: u64, value: u64) {
    let Some(slot) = FROM_USER.get(kind as usize) else {
        println!("  ring 3        reported unknown kind {kind} = {value:#x}");
        return;
    };
    slot.store(value, Ordering::Relaxed);
    SEEN.fetch_or(1 << kind, Ordering::Relaxed);

    let name = match kind {
        REPORT_CS => "cs",
        REPORT_KERNEL_POINTER => "kernel pointer refused",
        REPORT_UNMAPPED_POINTER => "unmapped pointer refused",
        REPORT_UPTIME => "uptime (us)",
        _ => "unknown",
    };
    println!("  ring 3        {name} = {value:#x}");
}

/// What ring 3 reported for `kind`, or `None` if it never did.
///
/// Behind the test feature because reading the store is what the tests do; a
/// normal boot sees these go past on the console as they arrive.
#[cfg(feature = "selftest")]
pub fn reported(kind: u64) -> Option<u64> {
    let slot = FROM_USER.get(kind as usize)?;
    let seen = SEEN.load(Ordering::Relaxed) & (1 << kind) != 0;
    seen.then(|| slot.load(Ordering::Relaxed))
}
