//! Where things are: the kernel image, and the virtual address space it lives
//! in.
//!
//! The bootloader derives the image's page permissions from the ELF program
//! headers, but the kernel never sees those: it is handed a base address and a
//! size, not a segment table. Phase 3 has to rebuild those mappings itself, so
//! the boundaries come back through symbols the linker script emits instead.
//!
//! Every symbol here is 4 KiB aligned by `kernel/linker.ld`, and that alignment
//! is what makes W^X expressible at all -- a page shared between `.text` and
//! `.data` would have to be both writable and executable.

use crate::memory::VirtAddr;

/// The first PML4 slot the kernel owns.
///
/// Slots 0..256 are the lower half and belong to whatever process is loaded;
/// 256..512 are the kernel's, identical in every address space. The split is
/// not a convention -- it is where the sign extension in a canonical address
/// changes, so the two halves are as far apart as the architecture allows.
///
/// Phase 6 promised never to *remove* an entry from the kernel's half, which is
/// what lets a process copy those slots once at creation and never resync.
pub const KERNEL_PML4_START: usize = 256;

/// The kernel heap, and how much of it there is.
///
/// PML4 slot 384, chosen to be nowhere near anything else: the direct map is
/// slot 256, the scratch page 510, the image and stack 511. A pointer that has
/// gone wrong lands in unmapped space rather than in something load-bearing.
///
/// Fixed, and never grown. That is what lets the allocator be a leaf -- it
/// takes one lock and calls nothing, so there is no lock order to get wrong and
/// no way for an allocation to end up waiting on the mapper. 16 MiB is 3% of a
/// 512 MiB machine and holds a framebuffer back buffer for any mode the console
/// supports.
pub const HEAP_BASE: VirtAddr = VirtAddr::new(0xffff_c000_0000_0000);
pub const HEAP_SIZE: usize = 16 * 1024 * 1024;

/// Where task kernel stacks live.
///
/// PML4 slot 416, a long way from the heap's 384 and the scratch page's 510, so
/// a stack pointer that has run past its own guard lands in unmapped space
/// rather than in heap metadata. Stacks sit at `TASK_STACKS + id * STRIDE`, so
/// the `cr2` in a fault dump names the task by arithmetic.
///
/// 64 KiB each, matching the boot stack rather than the 16 KiB IST stacks, and
/// the difference in reasoning is the point. An IST stack only has to hold a
/// register dump and a backtrace taken on a stack that is already known bad.
/// A task stack has to hold everything the task does *and* be able to take a
/// page fault and report it -- fifteen lines of formatted output through the
/// console, a backtrace, possibly a scroll -- because `idt::ist_for` gives an
/// interrupt stack to `#DF` and NMI and to nothing else.
///
/// The stride includes one unmapped page below each stack. That guard is not
/// decoration: the timer runs on the interrupted task's own stack, so a task
/// that overflows does it inside an interrupt frame, and the guard is what
/// turns that into the `#DF` on IST1 that phase 1 built and still tests.
pub const TASK_STACKS: VirtAddr = VirtAddr::new(0xffff_d000_0000_0000);
pub const TASK_STACK_SIZE: usize = 64 * 1024;
pub const TASK_STACK_STRIDE: usize = TASK_STACK_SIZE + 4096;

/// A slice of address space nothing else claims, for mapping something
/// temporarily and proving it worked.
///
/// PML4 slot 510: below the kernel's own slot 511 and a long way above the
/// direct map's 256, so a mistake here cannot land on anything that matters.
pub const SCRATCH_BASE: VirtAddr = VirtAddr::new(0xffff_ff00_0000_0000);

// Addresses, not objects. A linker symbol has no value, only a location, so
// every use below goes through `&raw const` -- reading one would load whatever
// byte happens to sit at the boundary.
unsafe extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
    static __text_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __data_start: u8;
    static __data_end: u8;
}

macro_rules! address_of {
    ($symbol:ident) => {
        VirtAddr::new(&raw const $symbol as u64)
    };
}

/// What the image occupies in virtual memory, as `[start, end)`.
pub fn kernel() -> (VirtAddr, VirtAddr) {
    (address_of!(__kernel_start), address_of!(__kernel_end))
}

/// One contiguous run of the image that wants a single permission set.
pub struct Section {
    pub name: &'static str,
    pub start: VirtAddr,
    pub end: VirtAddr,
    pub writable: bool,
    pub executable: bool,
}

impl Section {
    pub fn len(&self) -> u64 {
        self.end.as_u64() - self.start.as_u64()
    }
}

/// The image split by permission, in address order.
///
/// This mirrors the three `PT_LOAD`s in the linker script one for one, and it
/// is the same split the bootloader already applies. Reproducing it rather than
/// mapping the image as one blob is the entire point: collapse these and the
/// kernel's own text becomes writable.
pub fn sections() -> [Section; 3] {
    [
        Section {
            name: ".text",
            start: address_of!(__text_start),
            end: address_of!(__text_end),
            writable: false,
            executable: true,
        },
        Section {
            name: ".rodata",
            start: address_of!(__rodata_start),
            end: address_of!(__rodata_end),
            writable: false,
            executable: false,
        },
        // `.bss` rides along in here: the linker script puts it in the same
        // PT_LOAD as `.data`, and it wants the same permissions.
        Section {
            name: ".data",
            start: address_of!(__data_start),
            end: address_of!(__data_end),
            writable: true,
            executable: false,
        },
    ]
}
