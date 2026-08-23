//! What the kernel knows about the machine, in memory the kernel owns.
//!
//! [`BootInfo`] is a struct in the bootloader's memory, described by the
//! bootloader's region list, and phase 3 could not reclaim that memory for one
//! reason: `memory::reclaim` iterates the very array it would be freeing. Since
//! releasing a frame does not zero it, the loop would have finished, returned
//! the right answers, and left the corruption to arrive later from an unrelated
//! `alloc`.
//!
//! With a heap the answer is to stop reading the handoff at all. Everything the
//! kernel needs is copied here once, the region list into a `Vec`, and the
//! memory it came in goes back on the pile.
//!
//! The enforcement is scope, and it has to be. `&'static BootInfo` is `Copy`:
//! it cannot be moved away, dropped, or shadowed in any way the compiler will
//! police, so passing it to a function does not take it away from the caller.
//! Only not having one does. That is why `kmain` is two lines -- see the
//! `bring_up` / `run` split in `main.rs`.

use alloc::vec::Vec;

use xnuil_boot_info::{BootInfo, FramebufferInfo, MemoryRegion};

pub struct Machine {
    /// The memory map, copied. This is the field the whole module exists for.
    pub regions: Vec<MemoryRegion>,

    pub framebuffer: FramebufferInfo,
    pub physical_memory_offset: u64,
    pub max_phys: u64,
    pub kernel_phys_base: u64,
    pub kernel_virt_base: u64,
    pub kernel_size: u64,
    pub kernel_stack_top: u64,
    pub kernel_stack_size: u64,
    /// The ring-3 program the bootloader read off the ESP, or an empty slice
    /// when there was none. Direct-map, and it stays valid because the region
    /// it lives in has its own `MemoryKind` that `reclaim` does not touch.
    pub initrd: &'static [u8],

    /// Physical, not direct-map: the one field the handoff carries that way,
    /// and phase 5 has to remember it when it goes looking for the RSDP.
    pub rsdp_addr: u64,
    pub uefi_system_table: u64,

    /// Whether COM1 answered its loopback probe. A fact about this boot rather
    /// than about the machine, but it is wanted after the handoff is gone and
    /// this is the thing that outlives it.
    pub serial_present: bool,
}

impl Machine {
    /// Read the handoff for the last time.
    ///
    /// # Safety
    /// `boot_info` must have been validated, the direct map must still cover
    /// its region array, and there must be a heap. Nothing may read `boot_info`
    /// after this returns.
    pub unsafe fn adopt(boot_info: &BootInfo, serial_present: bool) -> Self {
        let regions = unsafe { boot_info.regions() }.to_vec();

        Self {
            regions,
            framebuffer: boot_info.framebuffer,
            physical_memory_offset: boot_info.physical_memory_offset,
            max_phys: boot_info.max_phys,
            kernel_phys_base: boot_info.kernel_phys_base,
            kernel_virt_base: boot_info.kernel_virt_base,
            kernel_size: boot_info.kernel_size,
            kernel_stack_top: boot_info.kernel_stack_top,
            kernel_stack_size: boot_info.kernel_stack_size,
            initrd: if boot_info.initrd_len == 0 {
                &[]
            } else {
                unsafe {
                    core::slice::from_raw_parts(
                        boot_info.initrd_ptr as *const u8,
                        boot_info.initrd_len as usize,
                    )
                }
            },
            rsdp_addr: boot_info.rsdp_addr,
            uefi_system_table: boot_info.uefi_system_table,
            serial_present,
        }
    }

    /// Address range of the kernel stack as `(lowest, one past highest)`.
    pub const fn kernel_stack_range(&self) -> (u64, u64) {
        (
            self.kernel_stack_top - self.kernel_stack_size,
            self.kernel_stack_top,
        )
    }
}
