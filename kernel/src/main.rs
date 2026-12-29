//! xnuil: an x86-64 teaching kernel.
//!
//! Entered by our own UEFI bootloader, already in long mode and already in the
//! higher half. Phase 0 proved that handoff worked; phase 1 took ownership of
//! the descriptor tables, so a mistake produces a register dump instead of a
//! reboot; phase 2 the physical frames; phase 3 the page tables themselves; and
//! phase 4 a heap, at which point nothing the bootloader built is still in use
//! -- not even the handoff struct -- and all of it is back on the pile. Phase 5
//! sets `IF` and gives the kernel a clock; phase 6 gives it more than one thing
//! to run, so it idles rather than halting when it is done booting. Userspace
//! lands on top of that.

#![no_std]
#![no_main]

// `alloc` ships precompiled for x86_64-unknown-none, exactly as `core` does, so
// this costs no build-std and no third-party crate. Nothing above `heap::init`
// in `kmain` may use it.
extern crate alloc;

mod acpi;
mod arch;
mod backtrace;
mod console;
mod drivers;
mod fault;
mod heap;
mod initrd;
mod input;
mod layout;
mod machine;
mod memory;
mod network;
mod power;
mod process;
mod report;
mod sched;
mod shell;
mod socket;
#[cfg(feature = "selftest")]
#[macro_use]
mod selftest;
mod sync;
mod task;
mod time;
mod uaccess;

use xnuil_boot_info::BootInfo;

use arch::x86_64::cpu;
#[cfg(not(feature = "selftest"))]
use console::framebuffer::Color;
use machine::Machine;

/// Only characters the console's font has.
#[cfg(not(feature = "selftest"))]
const LOGO: &str = r"
                          _   _
  __  __  _ __    _   _  (_) | |
  \ \/ / | '_ \  | | | | | | | |
   >  <  | | | | | |_| | | | | |
  /_/\_\ |_| |_|  \__,_| |_| |_|
";

/// Entry point. The bootloader `jmp`s here with a [`BootInfo`] in `rdi`, on a
/// stack whose next page down is deliberately unmapped.
///
/// Two lines, and the split is load-bearing rather than tidy. `&'static
/// BootInfo` is `Copy`: it cannot be moved out of a scope, dropped, or shadowed
/// in any way the compiler will police, so "we are finished with the handoff"
/// is not something a comment can enforce. [`run`] does not take one, and that
/// is the enforcement -- by the time it starts, reading the handoff is not a
/// mistake anyone can make, because there is nothing to read it through.
#[unsafe(no_mangle)]
extern "sysv64" fn kmain(boot_info: &'static BootInfo) -> ! {
    let machine = bring_up(boot_info);
    run(machine)
}

/// Everything that is allowed to read the handoff, ending with copying the
/// parts worth keeping out of it.
fn bring_up(boot_info: &'static BootInfo) -> Machine {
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

    // Deliberately after the IDT. A bug in a brand-new allocator that runs
    // before there is a fault handler is a triple fault and a silent reboot;
    // the same bug after it is a page fault with cr2 and a backtrace.
    unsafe { memory::init(boot_info) };

    // Same argument, one level up: the mapper allocates the frames it builds
    // tables out of, so it runs after the allocator, and it checks the address
    // space it is about to move onto before it moves onto it.
    println!();
    println!("paging");
    unsafe { memory::paging::init(boot_info) };

    // The mapper exists, so the heap can have somewhere to live. Nothing above
    // this line is allowed to allocate.
    unsafe { heap::init() };

    // The last read of the handoff, and the first `Vec` in the kernel.
    unsafe { Machine::adopt(boot_info, serial_present) }
}

/// Everything after, with no way to reach the handoff.
fn run(machine: Machine) -> ! {
    // Leaked, and not out of laziness. `run` never returns, so this value lives
    // for the rest of the boot either way -- the leak changes nothing about its
    // lifetime and everything about who can see it. A task is handed one `u64`
    // by `sched::spawn`, and `mem` wants the memory map, which lives here and
    // nowhere else.
    //
    // Deliberately still not a global. Phase 4's argument was that scope is the
    // enforcement: what must not be reachable is the *handoff*, and this is the
    // kernel's own copy of the parts worth keeping. A `&'static` handed to one
    // task is a much smaller claim than a static anything can read.
    let machine: &'static Machine = alloc::boxed::Box::leak(alloc::boxed::Box::new(machine));
    // Only now: until cr3 moved, the bootloader's page tables were both in this
    // memory and in use.
    let reclaimed = memory::reclaim(&machine.regions);
    // And only now for this one: the region list being iterated is the kernel's
    // own copy, and the memory being freed is what it was copied out of.
    let handoff = memory::reclaim_handoff(&machine.regions);

    // Wants the heap, so it cannot happen up in `bring_up` -- which is exactly
    // why the back buffer has to be primed from what is already on screen
    // rather than started blank.
    let back_buffer = console::enable_back_buffer();

    // Before anything can set `IF`. The firmware leaves both 8259s configured
    // at the legacy vectors, where the master's lines sit on top of the
    // exception range -- see the module docs.
    unsafe { arch::x86_64::pic::remap_and_mask() };

    // Wants the heap: the tables are copied into `Vec`s rather than left as
    // pointers into firmware memory. Programs nothing -- it only answers
    // questions the next steps ask.
    if let Err(error) = unsafe { acpi::init(machine) } {
        println!("  acpi: unreadable ({error:?}); the pit fallback will be used");
    }

    if let Err(error) = unsafe { arch::x86_64::apic::init(acpi::local_apic_address()) } {
        println!("  apic: not usable ({error:?}); the pit fallback will be used");
    }

    // Measures both clocks against one PIT window and starts whichever timer it
    // ended up with. Still nothing delivered: `IF` is clear until below.
    let timer = unsafe { time::init() };

    // After the local APIC, because whether it is enabled is what decides
    // between the two routes IRQ1 can take. Maps a register window and reads a
    // version; unmasks nothing.
    if let Err(error) = unsafe { arch::x86_64::ioapic::init() } {
        println!("  io apic       not usable ({error:?}); irq1 will need the 8259");
    }

    // Still before the `sti`, so the first keystroke cannot arrive until the
    // machine is ready for one.
    if let Err(error) = unsafe { drivers::ps2::init() } {
        println!("  keyboard      not usable ({error:?})");
    }

    // The other way in. Same shape as the keyboard, one line later, and the
    // reason `just run-headless` stops being a one-way log.
    if let Err(error) = unsafe { drivers::serial::init_receive(machine.serial_present) } {
        println!("  serial in     not usable ({error:?})");
    }

    // Needs the clock, to wait for the card to reset.
    match unsafe { drivers::e1000::init() } {
        Ok(()) => network::init(),
        Err(error) => println!("  network card  not usable ({error:?})"),
    }

    // The test build wants this context too -- a failing fault test is much
    // easier to read next to cr3 and the memory totals -- just without the
    // forty-line region dump.
    // Before the `sti`, so that everything measured above survives on the wire
    // even if turning interrupts on is what kills the machine.
    report::boot(
        machine,
        reclaimed,
        handoff,
        back_buffer,
        !cfg!(feature = "selftest"),
    );

    // Parsed and mapped before `sti`, entered after. Building the tree and
    // running in it are separate failures with separate causes, and keeping
    // them apart means the mappings can be inspected from ring 0 -- by the
    // pre-flight, by the report, and by the tests -- where a wrong answer is
    // still printable.
    // Before anything can ask for a program by name. A syscall has no
    // `Machine`, so the initramfs is published where one can reach it.
    unsafe { shell::publish_initrd(machine.initrd) };

    let init = load_init(machine);
    let placement = init.as_ref().map(process::Process::placement);

    // Only useful with something to run, and harmless without: turning
    // `syscall` on does not by itself let anything reach it.
    if !unsafe { arch::x86_64::syscall::init() } {
        println!("  syscall       unsupported; no userspace this boot");
    }

    // Four phases after `enable_interrupts` was deleted for having no safe
    // caller. Everything below this line runs on a live machine, which is the
    // point: the tests are the regression test for this phase.
    if timer != time::Source::None {
        unsafe { cpu::enable_interrupts() };
        report::clock_round_trip();

        // The boot context adopts itself as task 0 rather than being
        // special-cased: its saved `rsp` is meaningless until something
        // switches away from it, which is exactly when `switch_to` writes it.
        // So there is no "task zero is different" branch in the scheduler.
        unsafe { sched::init(machine.kernel_stack_range()) };
        sched::spawn("idle", sched::idle, 0).expect("could not spawn the idle task");
        // Before anything can exit. A reaper spawned late would find work
        // already waiting, which is fine -- but a reaper never spawned at all
        // looks exactly like one that is working, right up until the machine
        // runs out of frames.
        sched::spawn("reaper", sched::reaper, 0).expect("could not spawn the reaper");

        // Only when something is going to feed it. A decoder task with no
        // keyboard blocks on the first call and never wakes, which is a task
        // stuck `Blocked` forever -- indistinguishable on the report from the
        // bug this phase can actually have.
        if drivers::ps2::route() != drivers::ps2::Route::None {
            sched::spawn("kbd", input::decoder, 0).expect("could not spawn the decoder task");
        }
        if drivers::serial::route() != drivers::serial::Route::None {
            sched::spawn("com1", input::terminal, 0).expect("could not spawn the serial decoder");
        }

        // After the scheduler exists, because the moment it is runnable the
        // timer can preempt into it.
        if let Some(process) = init {
            match sched::spawn_user("init", process) {
                Ok(id) => println!("  init          {id:?}, entering ring 3"),
                Err(error) => println!("  init          will not start ({error:?})"),
            }
        }
        report::tasks();
    } else {
        println!("xnuil: no usable timer; leaving interrupts off");
    }

    if let Some(placement) = placement {
        println!(
            "  init          entry {:#018x} stack {:#018x} pml4 {:#018x}",
            placement.entry,
            placement.stack_top,
            placement.root.start().as_u64(),
        );
        // What the tree answered when it was built. `preflight` already refused
        // to run anything that got these wrong, so this is the boot saying which
        // questions it asked rather than reporting a result in doubt.
        println!(
            "                reachable from ring 3: program {}, kernel {}, {} stray user bits",
            report::yes_no(placement.reachable.program),
            report::yes_no(!placement.reachable.kernel_hidden),
            placement.reachable.strays,
        );
    }

    #[cfg(feature = "selftest")]
    selftest::run(machine, placement);

    #[cfg(not(feature = "selftest"))]
    {
        console::set_color(Color::YELLOW);
        // At the end, or the report would push it off the screen.
        println!("{LOGO}");
        let typeable = drivers::ps2::route() != drivers::ps2::Route::None
            || drivers::serial::route() != drivers::serial::Route::None;
        match typeable {
            false => println!("phase 10: no way in. Nothing to type at."),
            true => println!("phase 10 complete: programs start, and end."),
        }
        console::set_color(Color::WHITE);

        // The reader. Only here: under `--features selftest` it would race the
        // suite for the console and interleave keystrokes with results.
        if typeable {
            sched::spawn("xsh", shell::xsh, machine as *const Machine as u64)
                .expect("could not spawn the shell");
        }

        // Not under `--features selftest`, where the suite uses the card.
        if drivers::e1000::vector().is_some() {
            sched::spawn("net", network::network, 0).expect("could not spawn the network task");
            if let Err(error) = shell::spawn_named("hello-server") {
                println!("  hello-server  will not start ({error})");
            }
        }

        // Not `halt_forever`. The machine now idles rather than stopping: the
        // idle task halts, the timer wakes it, and finding nothing to do it
        // halts again.
        sched::exit(sched::ExitStatus::Code(0))
    }
}

/// Parse and lay out the program the bootloader carried across, if there is one.
///
/// Not fatal when there is not, and not fatal when it will not load. A kernel
/// that refuses to boot without a shell is worse than one that says why it has
/// none -- and at this point in the boot everything else already works, so
/// there is a console to say it on.
fn load_init(machine: &Machine) -> Option<process::Process> {
    if machine.initrd.is_empty() {
        println!("  init          absent; no userspace this boot");
        return None;
    }

    // A bootloader from before phase 9 would hand over a bare ELF here, and
    // `BOOT_VERSION` already refuses that pairing -- so reaching this with
    // something that is not an archive means the file on the ESP is not one.
    let Some(image) = initrd::find(machine.initrd, "xnuil-init") else {
        println!("  init          no `xnuil-init` in the initramfs; no userspace this boot");
        return None;
    };

    match process::Process::load(image) {
        Ok(process) => {
            let (low, high) = process::Process::span(image).unwrap_or((0, 0));
            println!("  init          {low:#018x}..{high:#018x}");
            Some(process)
        }
        Err(error) => {
            println!("  init          will not load ({error:?}); no userspace this boot");
            None
        }
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    // Nothing after a panic returns, so there is nothing to restore and no
    // reason to let anything else run. This also stops `seize` from putting
    // `IF` back: it goes through the console's interrupt-safe lock, which saves
    // the flag and restores it, and a timer tick interleaved into a panic
    // message is a mess for no benefit.
    cpu::disable_interrupts();

    // Never take the console lock the normal way here: the panic may well have
    // happened while it was held, and hanging on it would lose the message.
    console::_print_panic(format_args!("\nxnuil PANIC: {info}\n"));
    backtrace::print_here();

    #[cfg(feature = "selftest")]
    arch::x86_64::qemu::exit(arch::x86_64::qemu::EXIT_FAILURE);
    #[cfg(not(feature = "selftest"))]
    cpu::halt_forever()
}
