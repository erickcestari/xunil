//! Building the page tables the kernel starts life on.
//!
//! While this runs we are still on the firmware's identity map, so a physical
//! address and the address we dereference are the same number. That is the only
//! reason this code can write to tables it has just allocated without mapping
//! them first, and it stops being true the instant `cr3` is loaded.

use crate::uefi::Status;
use crate::uefi::boot_services::BootServices;
use crate::uefi::memory::MemoryType;

pub const PAGE_SIZE: u64 = 4096;
pub const LARGE_PAGE_SIZE: u64 = 2 * 1024 * 1024;
pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
pub const NO_CACHE: u64 = 1 << 4;
pub const HUGE: u64 = 1 << 7;
pub const NO_EXECUTE: u64 = 1 << 63;

/// Physical address bits of a page-table entry.
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

const IA32_EFER: u32 = 0xc000_0080;
const EFER_NXE: u64 = 1 << 11;

unsafe fn rdmsr(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    unsafe {
        core::arch::asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags));
    }
    ((high as u64) << 32) | (low as u64)
}

unsafe fn wrmsr(msr: u32, value: u64) {
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Does this CPU implement the NX bit? CPUID leaf `0x8000_0001`, EDX bit 20.
fn nx_supported() -> bool {
    let max_extended: u32;
    unsafe {
        core::arch::asm!(
            "push rbx", "cpuid", "pop rbx",
            inlateout("eax") 0x8000_0000u32 => max_extended,
            lateout("ecx") _, lateout("edx") _,
            options(nostack, preserves_flags),
        );
    }
    if max_extended < 0x8000_0001 {
        return false;
    }
    let edx: u32;
    unsafe {
        core::arch::asm!(
            "push rbx", "cpuid", "pop rbx",
            inlateout("eax") 0x8000_0001u32 => _,
            lateout("ecx") _, lateout("edx") edx,
            options(nostack, preserves_flags),
        );
    }
    edx & (1 << 20) != 0
}

const fn pml4_index(virt: u64) -> usize {
    ((virt >> 39) & 0x1ff) as usize
}
const fn pdpt_index(virt: u64) -> usize {
    ((virt >> 30) & 0x1ff) as usize
}
const fn pd_index(virt: u64) -> usize {
    ((virt >> 21) & 0x1ff) as usize
}
const fn pt_index(virt: u64) -> usize {
    ((virt >> 12) & 0x1ff) as usize
}

// Variants carry context that is read through `Debug` on the failure path.
#[allow(dead_code)]
#[derive(Debug)]
pub enum PagingError {
    Allocation(Status),
    /// The pool ran dry. Sized wrong, not a runtime condition to recover from.
    OutOfTables,
    /// Tried to map through an entry that is already a 2 MiB leaf.
    Overlap(u64),
    Misaligned(u64),
}

pub struct PageTables {
    /// Physical address of the PML4 — this is what goes into `cr3`.
    pub pml4: u64,
    pool_next: u64,
    pool_end: u64,
    pub pool_base: u64,
    pub pool_pages: usize,
    /// When the CPU has no NX bit, silently drop it rather than setting a
    /// reserved bit and taking a page fault on every access.
    nx_mask: u64,
}

impl PageTables {
    /// Reserve a pool of pages for tables and allocate an empty PML4.
    ///
    /// Tables come from one bump-allocated pool rather than individual
    /// `AllocatePages` calls: it keeps them contiguous, makes them a single
    /// labelled region in the memory map the kernel receives, and means the
    /// table allocator cannot fail halfway through building a mapping.
    pub fn new(
        bs: &BootServices,
        pool_pages: usize,
        memory_type: MemoryType,
    ) -> Result<Self, PagingError> {
        let pool_base = bs
            .allocate_pages(memory_type, pool_pages)
            .map_err(PagingError::Allocation)?;
        unsafe { core::ptr::write_bytes(pool_base as *mut u8, 0, pool_pages * PAGE_SIZE as usize) };

        let nx = nx_supported();
        if nx {
            // Setting NX bits in entries before EFER.NXE is enabled makes bit 63
            // a reserved bit, and every access faults. Order matters here.
            unsafe { wrmsr(IA32_EFER, rdmsr(IA32_EFER) | EFER_NXE) };
        }

        let mut tables = Self {
            pml4: 0,
            pool_next: pool_base,
            pool_end: pool_base + pool_pages as u64 * PAGE_SIZE,
            pool_base,
            pool_pages,
            nx_mask: if nx { u64::MAX } else { !NO_EXECUTE },
        };
        tables.pml4 = tables.alloc_table()?;
        Ok(tables)
    }

    pub const fn nx_available(&self) -> bool {
        self.nx_mask == u64::MAX
    }

    fn alloc_table(&mut self) -> Result<u64, PagingError> {
        if self.pool_next >= self.pool_end {
            return Err(PagingError::OutOfTables);
        }
        let page = self.pool_next;
        self.pool_next += PAGE_SIZE;
        Ok(page)
    }

    /// Pages of the pool actually consumed, for reporting.
    pub fn pages_used(&self) -> usize {
        ((self.pool_next - self.pool_base) / PAGE_SIZE) as usize
    }

    fn entry(&self, table: u64, index: usize) -> u64 {
        unsafe { *(table as *const u64).add(index) }
    }

    fn set_entry(&mut self, table: u64, index: usize, value: u64) {
        unsafe { *(table as *mut u64).add(index) = value }
    }

    /// Follow an entry down a level, creating the next table if absent.
    ///
    /// Intermediate entries are always `PRESENT | WRITABLE` and never `NX`:
    /// the CPU takes the *most restrictive* write permission and the *union* of
    /// NX across the walk, so restrictive intermediates would clamp every leaf
    /// beneath them. Permissions belong on the leaf.
    fn next_table(&mut self, table: u64, index: usize) -> Result<u64, PagingError> {
        let existing = self.entry(table, index);
        if existing & PRESENT != 0 {
            if existing & HUGE != 0 {
                return Err(PagingError::Overlap(existing));
            }
            return Ok(existing & ADDR_MASK);
        }
        let new = self.alloc_table()?;
        self.set_entry(table, index, new | PRESENT | WRITABLE);
        Ok(new)
    }

    /// Map one 2 MiB page.
    pub fn map_large(&mut self, virt: u64, phys: u64, flags: u64) -> Result<(), PagingError> {
        if !virt.is_multiple_of(LARGE_PAGE_SIZE) || !phys.is_multiple_of(LARGE_PAGE_SIZE) {
            return Err(PagingError::Misaligned(virt | phys));
        }
        let pdpt = self.next_table(self.pml4, pml4_index(virt))?;
        let pd = self.next_table(pdpt, pdpt_index(virt))?;
        let value = (phys & ADDR_MASK) | ((flags | PRESENT | HUGE) & self.nx_mask);
        self.set_entry(pd, pd_index(virt), value);
        Ok(())
    }

    /// Map one 4 KiB page.
    pub fn map(&mut self, virt: u64, phys: u64, flags: u64) -> Result<(), PagingError> {
        if !virt.is_multiple_of(PAGE_SIZE) || !phys.is_multiple_of(PAGE_SIZE) {
            return Err(PagingError::Misaligned(virt | phys));
        }
        let pdpt = self.next_table(self.pml4, pml4_index(virt))?;
        let pd = self.next_table(pdpt, pdpt_index(virt))?;
        let pt = self.next_table(pd, pd_index(virt))?;
        let value = (phys & ADDR_MASK) | ((flags | PRESENT) & self.nx_mask);
        self.set_entry(pt, pt_index(virt), value);
        Ok(())
    }

    /// Map `len` bytes with 2 MiB pages, rounding the length up.
    pub fn map_large_range(
        &mut self,
        virt: u64,
        phys: u64,
        len: u64,
        flags: u64,
    ) -> Result<(), PagingError> {
        let mut offset = 0u64;
        while offset < len {
            self.map_large(virt + offset, phys + offset, flags)?;
            offset += LARGE_PAGE_SIZE;
        }
        Ok(())
    }

    /// Map `len` bytes with 4 KiB pages, rounding the length up.
    pub fn map_range(
        &mut self,
        virt: u64,
        phys: u64,
        len: u64,
        flags: u64,
    ) -> Result<(), PagingError> {
        let mut offset = 0u64;
        while offset < len {
            self.map(virt + offset, phys + offset, flags)?;
            offset += PAGE_SIZE;
        }
        Ok(())
    }
}

/// How many pool pages a build covering `max_phys` bytes of address space needs.
///
/// One page directory covers 1 GiB, and we build two full-range mappings
/// (identity and direct), plus a handful of tables for the kernel and its stack.
pub fn pool_pages_for(max_phys: u64) -> usize {
    let gib = (max_phys.div_ceil(1024 * 1024 * 1024)) as usize;
    // 2 mappings x (1 PDPT + one PD per GiB), + PML4, + kernel/stack tables, + slack.
    2 * (1 + gib) + 16
}
