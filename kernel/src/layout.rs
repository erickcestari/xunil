//! Where the kernel image is, according to the linker.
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
