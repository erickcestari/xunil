//! The global descriptor table and the task state segment.
//!
//! Until this runs, the kernel is executing on the GDT the bootloader built,
//! which is fine but is not ours and has no TSS. After it, the kernel owns its
//! own segmentation and has dedicated stacks for the exceptions that cannot be
//! trusted to run on the interrupted one.

use core::mem::offset_of;

use crate::sync::Global;

use super::cpu::{self, DescriptorTablePointer};

/// Selector layout.
///
/// The order is dictated by `syscall`/`sysret`, which do not read the GDT at
/// all: `syscall` takes `cs` from `IA32_STAR[47:32]` and `ss` from that plus 8,
/// while `sysret` takes `ss` from `IA32_STAR[63:48]` plus 8 and `cs` from plus
/// 16. So with `STAR[47:32] = 0x08` and `STAR[63:48] = 0x10`, kernel data must
/// follow kernel code, and user code must follow user data. Reordering these
/// compiles, boots, and breaks in phase 7 in a way that looks like a fault in
/// the syscall handler.
pub const KERNEL_CODE: u16 = 0x08;
pub const KERNEL_DATA: u16 = 0x10;
pub const USER_DATA: u16 = 0x18;
pub const USER_CODE: u16 = 0x20;
pub const TSS: u16 = 0x28;

/// Null, four segments, and a TSS descriptor that occupies two slots because in
/// long mode a system descriptor is 16 bytes.
const GDT_ENTRIES: usize = 7;

// Long mode ignores the base and limit of code and data segments entirely; the
// values below are the conventional "flat" encoding, kept so the descriptors
// are recognisable next to any reference on the subject.
//
// Access byte: present | DPL | S=1 (code/data) | type.
// Flags nibble: granularity | default-size | long-mode | available.
const KERNEL_CODE_DESCRIPTOR: u64 = 0x00af_9a00_0000_ffff; // DPL 0, code, L=1
const KERNEL_DATA_DESCRIPTOR: u64 = 0x00cf_9200_0000_ffff; // DPL 0, data, writable
const USER_DATA_DESCRIPTOR: u64 = 0x00cf_f200_0000_ffff; // DPL 3, data, writable
const USER_CODE_DESCRIPTOR: u64 = 0x00af_fa00_0000_ffff; // DPL 3, code, L=1

/// Interrupt stack table slots. Index 0 in an IDT entry means "no IST", so
/// these are one-based.
pub const IST_DOUBLE_FAULT: u8 = 1;
pub const IST_NMI: u8 = 2;

/// Enough for a fault dump and a backtrace, and no more: these are static, and
/// there is no frame allocator until phase 2.
const IST_STACK_SIZE: usize = 16 * 1024;

#[repr(C, align(16))]
struct Stack([u8; IST_STACK_SIZE]);

impl Stack {
    const fn new() -> Self {
        Self([0; IST_STACK_SIZE])
    }
}

/// The stack `#DF` runs on. This is the difference between a stack overflow
/// printing "stack overflow" and the machine silently rebooting: the overflow
/// itself has already made the interrupted stack unusable, so the CPU cannot
/// push an exception frame onto it. IST gives the handler a stack that is
/// switched to unconditionally, from the TSS, no pushing required.
static DOUBLE_FAULT_STACK: Global<Stack> = Global::new(Stack::new());

/// NMIs can arrive at any moment, including partway through another handler.
static NMI_STACK: Global<Stack> = Global::new(Stack::new());

/// The 64-bit TSS. Long mode dropped hardware task switching, so all that
/// survives of this structure is a set of stack pointers: `rsp0..2` for
/// privilege-level changes and `ist1..7` for unconditional stack switches.
///
/// It is `packed(4)` because the layout is not naturally aligned — `rsp0` sits
/// at offset 4, immediately after a reserved `u32` — and getting that wrong
/// shifts every stack pointer the CPU reads.
#[repr(C, packed(4))]
pub struct Tss {
    _reserved0: u32,
    pub rsp0: u64,
    pub rsp1: u64,
    pub rsp2: u64,
    _reserved1: u64,
    pub ist1: u64,
    pub ist2: u64,
    pub ist3: u64,
    pub ist4: u64,
    pub ist5: u64,
    pub ist6: u64,
    pub ist7: u64,
    _reserved2: u64,
    _reserved3: u16,
    /// Set to the size of the TSS, which means "no I/O permission bitmap" and
    /// therefore no port access from ring 3.
    pub iomap_base: u16,
}

const _: () = assert!(offset_of!(Tss, rsp0) == 4);
const _: () = assert!(offset_of!(Tss, ist1) == 36);
const _: () = assert!(offset_of!(Tss, ist7) == 84);
const _: () = assert!(offset_of!(Tss, iomap_base) == 102);
const _: () = assert!(size_of::<Tss>() == 104);

impl Tss {
    const fn new() -> Self {
        Self {
            _reserved0: 0,
            rsp0: 0,
            rsp1: 0,
            rsp2: 0,
            _reserved1: 0,
            ist1: 0,
            ist2: 0,
            ist3: 0,
            ist4: 0,
            ist5: 0,
            ist6: 0,
            ist7: 0,
            _reserved2: 0,
            _reserved3: 0,
            iomap_base: 0,
        }
    }
}

static GDT: Global<[u64; GDT_ENTRIES]> = Global::new([0; GDT_ENTRIES]);
static TASK_STATE: Global<Tss> = Global::new(Tss::new());

/// Build the two halves of a 64-bit system descriptor for the TSS.
const fn tss_descriptor(base: u64, size: usize) -> (u64, u64) {
    let limit = (size - 1) as u64;
    let low = (limit & 0xffff)
        | ((base & 0x00ff_ffff) << 16)
        | (0x89 << 40) // present, DPL 0, type 9 = available 64-bit TSS
        | (((limit >> 16) & 0xf) << 48)
        | (((base >> 24) & 0xff) << 56);
    (low, base >> 32)
}

/// Highest address of a static stack, which is where its stack pointer starts.
fn stack_top(stack: &Global<Stack>) -> u64 {
    stack.get() as u64 + IST_STACK_SIZE as u64
}

/// Address range of the double-fault stack, as `(lowest, one past highest)`.
///
/// The self-test uses this to prove `#DF` really ran on IST1 rather than
/// happening to survive on the interrupted stack.
pub fn double_fault_stack_range() -> (u64, u64) {
    let base = DOUBLE_FAULT_STACK.get() as u64;
    (base, base + IST_STACK_SIZE as u64)
}

pub fn nmi_stack_range() -> (u64, u64) {
    let base = NMI_STACK.get() as u64;
    (base, base + IST_STACK_SIZE as u64)
}

/// Point `rsp0` at the stack the next ring 3 -> ring 0 transition should use.
///
/// Called on *every* context switch, not only when the incoming task is a
/// process. A kernel task cannot fault out of ring 3 and so cannot read this,
/// which makes "skip it for kernel tasks" look free -- and it is not: the value
/// left behind is the last *process* to run, and the next process to enter the
/// kernel lands on that one's stack, with both of them live in it. Two tasks
/// interleaved on one stack is not a fault, it is a corruption, and it needs
/// two processes and a particular interleaving to show up at all.
///
/// Cheap enough that being clever has nothing to win: one store to a cache line
/// the CPU is about to read anyway.
///
/// # Safety
/// `top` must be the top of a mapped, writable kernel stack.
pub unsafe fn set_kernel_stack(top: u64) {
    unsafe {
        // Not `get_mut`: the TSS is live, and a `&mut` to it while the CPU may
        // be reading it is exactly the aliasing `Global` exists to keep honest.
        (&raw mut (*TASK_STATE.get()).rsp0).write(top);
        // The same fact, in the place the other entry path reads it from. An
        // interrupt has the CPU load `rsp0` out of the TSS; `syscall` loads
        // nothing and leaves the stub to fetch it through `gs:`. One caller
        // writes both so they cannot drift.
        super::percpu::set_kernel_rsp(top);
    }
}

/// What `rsp0` currently holds. For the self-tests and the fault reporter.
pub fn kernel_stack() -> u64 {
    unsafe { (&raw const (*TASK_STATE.get()).rsp0).read() }
}

/// Install our GDT and TSS, and reload every segment register from them.
///
/// # Safety
/// Call once, early, with interrupts disabled.
pub unsafe fn init(kernel_stack_top: u64) {
    unsafe {
        let tss = TASK_STATE.get_mut();
        // The boot context's stack. Every switch overwrites this with the
        // incoming task's, through `set_kernel_stack`.
        tss.rsp0 = kernel_stack_top;
        tss.ist1 = stack_top(&DOUBLE_FAULT_STACK);
        tss.ist2 = stack_top(&NMI_STACK);
        tss.iomap_base = size_of::<Tss>() as u16;

        let (tss_low, tss_high) = tss_descriptor(TASK_STATE.get() as u64, size_of::<Tss>());

        let gdt = GDT.get_mut();
        gdt[0] = 0;
        gdt[(KERNEL_CODE / 8) as usize] = KERNEL_CODE_DESCRIPTOR;
        gdt[(KERNEL_DATA / 8) as usize] = KERNEL_DATA_DESCRIPTOR;
        gdt[(USER_DATA / 8) as usize] = USER_DATA_DESCRIPTOR;
        gdt[(USER_CODE / 8) as usize] = USER_CODE_DESCRIPTOR;
        gdt[(TSS / 8) as usize] = tss_low;
        gdt[(TSS / 8) as usize + 1] = tss_high;

        let pointer = DescriptorTablePointer::new(gdt.as_ptr() as u64, size_of_val(gdt));
        cpu::lgdt(&pointer);
        reload_segments();
        cpu::ltr(TSS);
    }
}

/// Make the CPU pick up the new descriptors.
///
/// `cs` cannot be assigned, so it takes a far return: push the new selector and
/// a return address, then `retfq` loads both at once.
///
/// # Safety
/// A GDT with our layout must already be loaded.
unsafe fn reload_segments() {
    unsafe {
        core::arch::asm!(
            "push {code}",
            "lea {scratch}, [rip + 2f]",
            "push {scratch}",
            "retfq",
            "2:",
            "mov ds, {data:x}",
            "mov es, {data:x}",
            "mov ss, {data:x}",
            // fs and gs are left null. Writing a selector to either one zeroes
            // its base, so phase 7 must load GS.base for the per-CPU block
            // strictly after this point, never before.
            "xor {scratch:e}, {scratch:e}",
            "mov fs, {scratch:x}",
            "mov gs, {scratch:x}",
            code = const KERNEL_CODE as i32,
            data = in(reg) KERNEL_DATA as u32,
            scratch = out(reg) _,
        );
    }
}
