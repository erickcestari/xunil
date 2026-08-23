//! Placing a parsed ELF64 image into freshly allocated UEFI pages.
//!
//! The parsing lives in the `xnuil-elf` crate, which the kernel also uses. What
//! stays here is the half that is specific to being a bootloader: allocating
//! through boot services, and putting the whole image in one *contiguous
//! physical block*.
//!
//! That contiguity is not incidental. It is what makes `kernel_phys_base` a
//! single number worth handing over -- the kernel's virtual-to-physical mapping
//! is then one uniform offset, and phase 3 rebuilds its own mappings from that
//! one field. The kernel's own loader deliberately does the opposite, because
//! it has a mapper and can put scattered frames at contiguous virtual
//! addresses.

use xnuil_elf::{Image, PAGE_SIZE, Segment};

use crate::uefi::Status;
use crate::uefi::boot_services::BootServices;
use crate::uefi::memory::MemoryType;

#[derive(Debug)]
pub struct LoadedKernel {
    /// Physical base of the one contiguous block holding the whole image.
    pub phys_base: u64,
    /// Lowest page-aligned virtual address of the image.
    pub virt_base: u64,
    /// Size of the image span in bytes, page-aligned.
    pub size: u64,
    pub entry: u64,
    image: Image,
}

impl LoadedKernel {
    pub fn segments(&self) -> &[Segment] {
        self.image.segments()
    }
}

// Variants carry context that is read through `Debug` on the failure path.
#[allow(dead_code)]
#[derive(Debug)]
pub enum ElfError {
    Parse(xnuil_elf::Error),
    Allocation(Status),
}

/// Parse `image` and copy its `PT_LOAD` segments into freshly allocated pages.
pub fn load(
    bs: &BootServices,
    image: &[u8],
    memory_type: MemoryType,
) -> Result<LoadedKernel, ElfError> {
    let parsed = xnuil_elf::parse(image).map_err(ElfError::Parse)?;

    let pages = (parsed.size / PAGE_SIZE) as usize;
    let phys_base = bs
        .allocate_pages(memory_type, pages)
        .map_err(ElfError::Allocation)?;

    // Zero first, so `.bss` and any inter-segment padding start clean.
    unsafe { core::ptr::write_bytes(phys_base as *mut u8, 0, parsed.size as usize) };

    for segment in parsed.segments() {
        if segment.file_size == 0 {
            continue;
        }
        let source = segment.file_offset as usize;
        let dest = phys_base + (segment.virt_addr - parsed.virt_base);
        unsafe {
            core::ptr::copy_nonoverlapping(
                image.as_ptr().add(source),
                dest as *mut u8,
                segment.file_size as usize,
            );
        }
    }

    Ok(LoadedKernel {
        phys_base,
        virt_base: parsed.virt_base,
        size: parsed.size,
        entry: parsed.entry,
        image: parsed,
    })
}
