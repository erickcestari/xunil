pub mod apic;
pub mod cpu;
pub mod gdt;
pub mod idt;
pub mod ioapic;
pub mod irq;
pub mod percpu;
pub mod pic;
pub mod pit;
pub mod port;
// Only the test build reports through the debug-exit device; a normal boot has
// nothing to say to it.
#[cfg(feature = "selftest")]
pub mod qemu;
pub mod syscall;
pub mod trap;

use xnuil_boot_info::BootInfo;

use crate::backtrace;

/// Take ownership of the descriptor tables.
///
/// Order matters: the IDT's entries name a code selector and IST slots that only
/// exist once the GDT and TSS are loaded, so a fault between the two would be
/// taken through a table pointing at nothing.
///
/// Interrupts stay disabled. There is no interrupt controller until phase 5, and
/// enabling them now would only let the firmware's leftover PIC state deliver
/// something at a vector nothing is ready for.
///
/// # Safety
/// Call once, from `kmain`, before anything can fault.
pub unsafe fn init(boot_info: &BootInfo) {
    unsafe {
        // Register the stacks a backtrace is allowed to walk before installing
        // the handler that walks them.
        // Not a table entry: this is the stack the kernel is standing on, and
        // phase 6 makes that a thing that changes. It is task 0's stack before
        // task 0 exists.
        let (stack_low, stack_high) = boot_info.kernel_stack_range();
        backtrace::set_current_stack(stack_low, stack_high);
        let (df_low, df_high) = gdt::double_fault_stack_range();
        backtrace::register_stack(df_low, df_high);
        let (nmi_low, nmi_high) = gdt::nmi_stack_range();
        backtrace::register_stack(nmi_low, nmi_high);

        gdt::init(boot_info.kernel_stack_top);
        // Strictly after `gdt::init`, which reloads every segment register --
        // and writing a segment register zeroes its hidden base. Installing the
        // per-CPU block first would leave `GS.base` at zero and the syscall stub
        // storing through a null pointer.
        percpu::init();
        idt::init();
    }
}
