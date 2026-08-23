//! Walking and editing page tables, through the direct map.
//!
//! Every table this touches is reached at `phys + PHYSICAL_MEMORY_OFFSET`, which
//! is the one thing that makes a mapper possible with no bootstrapping problem:
//! there is never a table that has to be mapped before it can be written. Phase
//! 2 built `PhysAddr` and the direct map for this.
//!
//! # Lock order
//!
//! `KERNEL_SPACE` is taken *before* `ALLOCATOR`, never the other way round.
//! Mapping needs frames for intermediate tables, so the mapper calls
//! `memory::alloc`; the frame allocator never calls back, because it reaches the
//! bitmap and the frames it zeroes through the direct map, which is a mapping
//! rather than a mapper call. Two consequences worth stating out loud:
//!
//! - Never `println!` while holding `KERNEL_SPACE`. The console lock is a leaf
//!   today, and the moment a console path maps anything that stops being true.
//! - When phase 4 or later adds demand paging, a `#PF` handler that takes
//!   `KERNEL_SPACE` deadlocks against a fault raised *inside* the mapper. That
//!   is when the fault path needs `try_lock`, the same shape `_print_panic`
//!   already uses for the console.

use core::fmt;

use super::addr::{Frame, Page, PhysAddr, VirtAddr};
use super::table::{Caching, ENTRIES, Entry, Flags, Level, PageSize, PageTable};
use crate::arch::x86_64::cpu;

/// Work out what this CPU can express in a page-table entry, and make sure it
/// really can.
///
/// Must run before any [`Entry`] is built. The bootloader also enables
/// `EFER.NXE`, but only behind its own CPUID check, and the kernel cannot see
/// which way that went -- so it re-derives rather than inherits. Setting the bit
/// twice is free; assuming it was set turns bit 63 from "no execute" into
/// "reserved", and then every access faults, including the fault handler's own
/// instruction fetch.
///
/// # Safety
/// Call once, early, before anything maps anything.
pub unsafe fn init_features() {
    let nx = cpu::has_nx();
    if nx {
        unsafe { cpu::wrmsr(cpu::IA32_EFER, cpu::rdmsr(cpu::IA32_EFER) | cpu::EFER_NXE) };
    }
    unsafe { super::table::set_features(nx, cpu::has_pat()) };
}

#[derive(Clone, Copy, Debug)]
pub enum MapError {
    /// The frame allocator is empty. Not recoverable here; the caller has to
    /// decide what to give up.
    OutOfMemory,
    AlreadyMapped(Page),
    NotMapped(Page),
    /// A 4 KiB operation met a 2 MiB leaf and was not allowed to split it.
    LargePage(Page),
    /// A 1 GiB leaf. Nothing here builds one, and splitting one is code that
    /// would never run.
    GiantPage(Page),
    Misaligned(u64),
    NonCanonical(VirtAddr),
}

/// What an address resolves to, and under what terms.
#[derive(Clone, Copy)]
pub struct Translation {
    /// The frame the *page* starts at, ignoring the offset within it.
    pub frame: Frame,
    /// The exact physical address, offset included.
    pub phys: PhysAddr,
    pub flags: Flags,
    pub caching: Caching,
    pub size: PageSize,
}

impl fmt::Debug for Translation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:#018x} {:?} {:?} {}",
            self.phys.as_u64(),
            self.flags,
            self.caching,
            self.size.name(),
        )
    }
}

/// A four-level page-table tree, identified by the frame holding its PML4.
///
/// The same type describes the tables the kernel built and the ones it is
/// running on, which is deliberate: the pre-flight check compares one against
/// the other, and being able to `translate` through both with identical code is
/// what makes that comparison mean anything.
pub struct AddressSpace {
    root: Frame,
    /// Frames spent on tables, for the boot report. Only counts what this
    /// instance allocated, so an adopted space reports zero.
    tables: usize,
}

impl AddressSpace {
    /// An empty tree: one zeroed frame, nothing mapped.
    pub fn new() -> Result<Self, MapError> {
        let root = super::alloc().ok_or(MapError::OutOfMemory)?;
        Ok(Self { root, tables: 1 })
    }

    /// Adopt whatever `cr3` currently points at.
    ///
    /// # Safety
    /// Sound only while `cr3` holds a well-formed PML4 the direct map covers,
    /// which is true from the first instruction of `kmain` onwards.
    pub unsafe fn active() -> Self {
        // cr3 carries flags in the low bits (PCD, PWT, or a PCID); the tree is
        // the frame those bits sit inside.
        Self {
            root: Frame::containing(PhysAddr::new(cpu::read_cr3())),
            tables: 0,
        }
    }

    pub const fn root(&self) -> Frame {
        self.root
    }

    /// Frames this instance spent on page tables.
    pub const fn tables(&self) -> usize {
        self.tables
    }

    /// Resolve an address, or `None` if nothing maps it.
    ///
    /// Read-only and therefore safe: the worst a wrong `root` can do is produce
    /// a wrong answer, and the direct map is what bounds the reads.
    pub fn translate(&self, addr: VirtAddr) -> Option<Translation> {
        if !addr.is_canonical() {
            return None;
        }

        let entry = table(self.root).get(addr.pml4_index());
        if !entry.is_present() {
            return None;
        }

        let entry = table(entry.frame()).get(addr.pdpt_index());
        if !entry.is_present() {
            return None;
        }
        if entry.is_huge(Level::Pdpt) {
            return Some(leaf_translation(entry, addr, PageSize::Size1GiB));
        }

        let entry = table(entry.frame()).get(addr.pd_index());
        if !entry.is_present() {
            return None;
        }
        if entry.is_huge(Level::Pd) {
            return Some(leaf_translation(entry, addr, PageSize::Size2MiB));
        }

        let entry = table(entry.frame()).get(addr.pt_index());
        if !entry.is_present() {
            return None;
        }
        Some(leaf_translation(entry, addr, PageSize::Size4KiB))
    }

    /// Map one 4 KiB page, splitting a 2 MiB leaf in the way if it finds one.
    ///
    /// # Safety
    /// Changes what an address means. The caller owns the consequences for
    /// anything already using it.
    pub unsafe fn map(
        &mut self,
        page: Page,
        frame: Frame,
        flags: Flags,
        caching: Caching,
    ) -> Result<(), MapError> {
        let addr = page.start();
        let pt = unsafe { self.page_table_for(page)? };
        let index = addr.pt_index();
        if table(pt).get(index).is_present() {
            return Err(MapError::AlreadyMapped(page));
        }
        table(pt).set(index, Entry::leaf(frame, flags, caching, PageSize::Size4KiB));
        // x86 does not cache non-present translations, so this is insurance
        // rather than necessity. It costs one instruction and deletes the entire
        // "forgot to flush" class of bug.
        unsafe { cpu::invlpg(addr.as_u64()) };
        Ok(())
    }

    /// Map one 2 MiB page. Both addresses must be 2 MiB aligned.
    ///
    /// # Safety
    /// As [`map`](Self::map).
    pub unsafe fn map_large(
        &mut self,
        page: Page,
        frame: Frame,
        flags: Flags,
        caching: Caching,
    ) -> Result<(), MapError> {
        let addr = page.start();
        let large = PageSize::Size2MiB.bytes();
        if !addr.as_u64().is_multiple_of(large) {
            return Err(MapError::Misaligned(addr.as_u64()));
        }
        if !frame.start().as_u64().is_multiple_of(large) {
            return Err(MapError::Misaligned(frame.start().as_u64()));
        }

        let pdpt = self.next_table(self.root, addr.pml4_index(), Level::Pml4, page)?;
        let pd = self.next_table(pdpt, addr.pdpt_index(), Level::Pdpt, page)?;
        let index = addr.pd_index();
        if table(pd).get(index).is_present() {
            return Err(MapError::AlreadyMapped(page));
        }
        table(pd).set(index, Entry::leaf(frame, flags, caching, PageSize::Size2MiB));
        unsafe { cpu::invlpg(addr.as_u64()) };
        Ok(())
    }

    /// Map `len` bytes with 4 KiB pages, rounding the length up. Returns pages.
    ///
    /// # Safety
    /// As [`map`](Self::map).
    pub unsafe fn map_range(
        &mut self,
        start: VirtAddr,
        phys: PhysAddr,
        len: u64,
        flags: Flags,
        caching: Caching,
    ) -> Result<usize, MapError> {
        let mut offset = 0u64;
        let mut pages = 0;
        while offset < len {
            unsafe {
                self.map(
                    Page::containing(VirtAddr::new(start.as_u64() + offset)),
                    Frame::containing(PhysAddr::new(phys.as_u64() + offset)),
                    flags,
                    caching,
                )?
            };
            offset += Page::SIZE;
            pages += 1;
        }
        Ok(pages)
    }

    /// Map `len` bytes with 2 MiB pages, rounding the length up. Returns pages.
    ///
    /// # Safety
    /// As [`map`](Self::map).
    pub unsafe fn map_large_range(
        &mut self,
        start: VirtAddr,
        phys: PhysAddr,
        len: u64,
        flags: Flags,
        caching: Caching,
    ) -> Result<usize, MapError> {
        let large = PageSize::Size2MiB.bytes();
        let mut offset = 0u64;
        let mut pages = 0;
        while offset < len {
            unsafe {
                self.map_large(
                    Page::containing_large(VirtAddr::new(start.as_u64() + offset)),
                    Frame::containing(PhysAddr::new(phys.as_u64() + offset)),
                    flags,
                    caching,
                )?
            };
            offset += large;
            pages += 1;
        }
        Ok(pages)
    }

    /// Change the permissions or memory type of an existing 4 KiB mapping,
    /// splitting a 2 MiB leaf first if that is what covers it.
    ///
    /// # Safety
    /// As [`map`](Self::map). Revoking write access to something the kernel is
    /// still writing is a `#PF`, not a compile error.
    pub unsafe fn protect(
        &mut self,
        page: Page,
        flags: Flags,
        caching: Caching,
    ) -> Result<(), MapError> {
        // Ask first, so protecting an unmapped address does not allocate a
        // page table for a leaf that will never exist.
        if self.translate(page.start()).is_none() {
            return Err(MapError::NotMapped(page));
        }

        // Splits if the page is currently covered by a 2 MiB leaf, so the entry
        // read back below is the 4 KiB one and its frame is this page's, not
        // the 2 MiB base `translate` would have reported.
        let pt = unsafe { self.page_table_for(page)? };
        let index = page.start().pt_index();
        let entry = table(pt).get(index);
        if !entry.is_present() {
            return Err(MapError::NotMapped(page));
        }
        table(pt).set(
            index,
            Entry::leaf(entry.frame(), flags, caching, PageSize::Size4KiB),
        );
        unsafe { cpu::invlpg(page.start().as_u64()) };
        Ok(())
    }

    /// [`protect`](Self::protect) over `len` bytes. Returns pages touched.
    ///
    /// # Safety
    /// As [`protect`](Self::protect).
    pub unsafe fn protect_range(
        &mut self,
        start: VirtAddr,
        len: u64,
        flags: Flags,
        caching: Caching,
    ) -> Result<usize, MapError> {
        let mut offset = 0u64;
        let mut pages = 0;
        while offset < len {
            unsafe {
                self.protect(
                    Page::containing(VirtAddr::new(start.as_u64() + offset)),
                    flags,
                    caching,
                )?
            };
            offset += Page::SIZE;
            pages += 1;
        }
        Ok(pages)
    }

    /// Remove a 4 KiB mapping and hand back the frame it pointed at.
    ///
    /// The frame is returned rather than freed: unmapping and deallocating are
    /// different decisions, and the guard page below the kernel stack is an
    /// unmap whose frame was never ours.
    ///
    /// Intermediate tables are deliberately *not* freed when they empty out.
    /// Doing that needs a per-table use count, and there is nothing yet that
    /// unmaps enough to care. Phase 4 revisits it.
    ///
    /// # Safety
    /// As [`map`](Self::map).
    pub unsafe fn unmap(&mut self, page: Page) -> Result<Frame, MapError> {
        let addr = page.start();

        let entry = table(self.root).get(addr.pml4_index());
        if !entry.is_present() {
            return Err(MapError::NotMapped(page));
        }
        let entry = table(entry.frame()).get(addr.pdpt_index());
        if !entry.is_present() {
            return Err(MapError::NotMapped(page));
        }
        if entry.is_huge(Level::Pdpt) {
            return Err(MapError::GiantPage(page));
        }
        let pd = entry.frame();
        let entry = table(pd).get(addr.pd_index());
        if !entry.is_present() {
            return Err(MapError::NotMapped(page));
        }
        // Refuse rather than guess. Unmapping 2 MiB because the caller said
        // 4 KiB is how 511 mappings disappear without anyone noticing.
        if entry.is_huge(Level::Pd) {
            return Err(MapError::LargePage(page));
        }

        let pt = table(entry.frame());
        let index = addr.pt_index();
        let leaf = pt.get(index);
        if !leaf.is_present() {
            return Err(MapError::NotMapped(page));
        }
        pt.set(index, Entry::EMPTY);
        unsafe { cpu::invlpg(addr.as_u64()) };
        Ok(leaf.frame())
    }

    /// Switch the CPU to this tree.
    ///
    /// # Safety
    /// Everything the current instruction stream, the current stack and the
    /// whole fault path can reach must already translate here, to the same
    /// physical addresses. Getting this wrong is a triple fault on the next
    /// instruction fetch, with no output at all -- which is what `preflight`
    /// exists to prevent.
    pub unsafe fn activate(&self) {
        unsafe { cpu::write_cr3(self.root.start().as_u64()) };
    }

    /// Turn a 2 MiB leaf into a page table of 512 4 KiB entries covering the
    /// same memory with the same permissions.
    ///
    /// # Safety
    /// As [`map`](Self::map), although this one is observationally a no-op: the
    /// range means exactly what it meant before.
    unsafe fn split(&mut self, page: Page) -> Result<(), MapError> {
        let addr = page.start();
        let pdpt = self.next_table(self.root, addr.pml4_index(), Level::Pml4, page)?;
        let pd = self.next_table(pdpt, addr.pdpt_index(), Level::Pdpt, page)?;

        let index = addr.pd_index();
        let leaf = table(pd).get(index);
        if !leaf.is_present() || !leaf.is_huge(Level::Pd) {
            return Err(MapError::NotMapped(page));
        }

        let base = leaf.frame();
        let flags = leaf.flags(PageSize::Size2MiB);
        // Decoded at 2 MiB and re-encoded at 4 KiB, which moves the PAT bit from
        // 12 to 7. Copying the raw entry instead would leave a stray bit 12 and
        // clear PS, and the walk would continue into a page of pixels.
        let caching = leaf.caching(PageSize::Size2MiB);

        let frame = super::alloc().ok_or(MapError::OutOfMemory)?;
        let pt = table(frame);
        for slot in 0..ENTRIES {
            pt.set(
                slot,
                Entry::leaf(
                    Frame::from_index(base.index() + slot),
                    flags,
                    caching,
                    PageSize::Size4KiB,
                ),
            );
        }

        // One aligned store swaps the leaf for a table pointer, so the range is
        // never unmapped even for an instant. That is what makes this safe to
        // do to the address space we are running on.
        table(pd).set(index, Entry::table(frame));
        self.tables += 1;

        // The TLB may still hold the 2 MiB entry. Invalidating all 512 is
        // unambiguous, and a split is rare enough that the cost is noise.
        let base_virt = addr.align_down(PageSize::Size2MiB.bytes()).as_u64();
        for slot in 0..ENTRIES as u64 {
            unsafe { cpu::invlpg(base_virt + slot * Page::SIZE) };
        }
        Ok(())
    }

    /// Walk down to the page table holding `page`, creating tables and
    /// splitting a 2 MiB leaf on the way if either is missing.
    ///
    /// # Safety
    /// As [`map`](Self::map).
    unsafe fn page_table_for(&mut self, page: Page) -> Result<Frame, MapError> {
        let addr = page.start();
        let pdpt = self.next_table(self.root, addr.pml4_index(), Level::Pml4, page)?;
        let pd = self.next_table(pdpt, addr.pdpt_index(), Level::Pdpt, page)?;

        let entry = table(pd).get(addr.pd_index());
        if entry.is_present() && entry.is_huge(Level::Pd) {
            unsafe { self.split(page)? };
        }
        self.next_table(pd, addr.pd_index(), Level::Pd, page)
    }

    /// Follow an entry down a level, allocating the next table if it is absent.
    ///
    /// `page` is carried only so a failure can name the address that caused it;
    /// a bare "there is a huge page in the way" is not a diagnosis.
    fn next_table(
        &mut self,
        from: Frame,
        index: usize,
        level: Level,
        page: Page,
    ) -> Result<Frame, MapError> {
        let existing = table(from).get(index);
        if existing.is_present() {
            if existing.is_huge(level) {
                return Err(match level {
                    Level::Pdpt => MapError::GiantPage(page),
                    _ => MapError::LargePage(page),
                });
            }
            return Ok(existing.frame());
        }

        let frame = super::alloc().ok_or(MapError::OutOfMemory)?;
        table(from).set(index, Entry::table(frame));
        self.tables += 1;
        Ok(frame)
    }
}

/// The direct-map view of a table. Every walk in this file goes through here.
fn table(frame: Frame) -> &'static PageTable {
    unsafe { PageTable::at(frame) }
}

fn leaf_translation(entry: Entry, addr: VirtAddr, size: PageSize) -> Translation {
    let offset = addr.as_u64() & (size.bytes() - 1);
    Translation {
        frame: entry.frame(),
        phys: PhysAddr::new(entry.addr().as_u64() + offset),
        flags: entry.flags(size),
        caching: entry.caching(size),
        size,
    }
}
