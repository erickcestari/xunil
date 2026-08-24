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

use xnuil_boot_info::{BootInfo, MemoryRegion};

use super::addr::{Frame, Page, PhysAddr, VirtAddr};
use super::table::{Caching, ENTRIES, Entry, Flags, Level, PageSize, PageTable};
use crate::arch::x86_64::cpu;
use crate::println;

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

    let pat = cpu::has_pat();
    if pat {
        unsafe { cpu::wrmsr(cpu::IA32_PAT, PAT_LAYOUT) };
    }

    unsafe { super::table::set_features(nx, pat) };
}

/// `IA32_PAT` with slot 4 changed from write-back to write-combining.
///
/// The reset value is `0x0007_0406_0007_0406`: WB, WT, UC-, UC, and then the
/// same four again. Slots 0 to 3 keep their architectural meanings, so every
/// entry that already exists means exactly what it meant; only slot 4 moves,
/// and nothing selects slot 4 without asking for it, because reaching it needs
/// the PAT bit that no entry sets by accident.
const PAT_LAYOUT: u64 = 0x0007_0401_0007_0406;

/// Assert that a `USER` mapping is being made in the lower half.
///
/// An internal invariant rather than a boundary check: every caller is kernel
/// code with a compile-time-known intent, so a violation is a bug in this
/// kernel and not bad input. It gets an assertion rather than a `MapError`
/// because there is no sensible way for a caller to handle it, and because of
/// what the failure looks like otherwise -- a `USER` leaf in the kernel's half
/// does not fault, does not corrupt anything, and does not print. It just means
/// ring 3 can read kernel memory, and nothing anywhere says so.
///
/// Only this direction. A lower-half mapping *without* `USER` is legal and
/// currently unused; if it were ever wrong, the program would fault on its
/// first instruction, which needs no assertion to notice.
fn check_user_half(addr: VirtAddr, flags: Flags) {
    assert!(
        !flags.contains(Flags::USER) || addr.pml4_index() < crate::layout::KERNEL_PML4_START,
        "USER mapping at {addr:?}, which is in the kernel's half of the address space",
    );
}

/// Reject an address the CPU would reject before the walk even started.
///
/// Worth checking rather than leaving to the hardware: the index helpers mask
/// to nine bits, so a non-canonical address does not fail to resolve here, it
/// resolves somewhere else entirely.
fn check_canonical(addr: VirtAddr) -> Result<(), MapError> {
    if addr.is_canonical() {
        Ok(())
    } else {
        Err(MapError::NonCanonical(addr))
    }
}

// Variants carry context that is read through `Debug` on the failure path.
#[allow(dead_code)]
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
    /// Tables this instance currently holds, for the boot report. Only counts
    /// what it allocated itself, so an adopted space reports zero -- and rises
    /// and falls as things are mapped and unmapped.
    tables: usize,
    /// Whether dropping this frees the tree.
    ///
    /// The same type describes a tree this value built and a *view* of one
    /// somebody else did, which was harmless while nothing was ever freed and
    /// is the whole question now. `active()` reads `cr3`; dropping that must not
    /// dismantle the address space the CPU is standing in.
    ///
    /// A flag rather than two types, because everything else about the two is
    /// identical -- the pre-flight compares one against the other and
    /// `translate` walks both with the same code, which was the argument for one
    /// type in the first place.
    owned: bool,
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        unsafe { self.free_lower_half() };
        super::free(self.root);
    }
}

impl AddressSpace {
    /// An empty tree: one zeroed frame, nothing mapped.
    pub fn new() -> Result<Self, MapError> {
        let root = super::alloc().ok_or(MapError::OutOfMemory)?;
        Ok(Self {
            root,
            tables: 1,
            owned: true,
        })
    }

    /// Free everything below the kernel's half, and nothing above it.
    ///
    /// Not a loop over [`unmap`](Self::unmap), for two reasons. That one frees a
    /// page table only when it empties and stops at the PDPT, so a tree taken
    /// apart a page at a time still leaks one frame per 512 GiB region and its
    /// PML4. And it asserts `tables > 0`, which is false for any space that did
    /// not build what it is dismantling.
    ///
    /// **The loop bound is the safety property.** `for_process` copies PML4
    /// slots 256..512 by *value*, so every process points at the kernel's own
    /// 256 PDPTs and at everything under them -- the direct map, the heap, this
    /// code. Walking one slot too far frees the kernel out from under every
    /// task including the one doing the freeing, and it would not fault here.
    /// It would fault later, elsewhere, in something with no connection to this.
    ///
    /// A 2 MiB leaf is skipped rather than freed. Nothing maps one in a process
    /// tree today; if something ever does, its 512 frames came from one
    /// allocation and handing back the first would be a lie about the other 511.
    ///
    /// # Safety
    /// Nothing may be using this tree. In particular it must not be `cr3`.
    unsafe fn free_lower_half(&mut self) {
        assert!(
            self.root != Frame::containing(PhysAddr::new(cpu::read_cr3())),
            "freeing the address space the CPU is running on",
        );

        for slot in 0..crate::layout::KERNEL_PML4_START {
            let pml4e = table(self.root).get(slot);
            if !pml4e.is_present() {
                continue;
            }
            let pdpt = pml4e.frame();

            for pdpt_index in 0..ENTRIES {
                let pdpte = table(pdpt).get(pdpt_index);
                if !pdpte.is_present() || pdpte.is_huge(Level::Pdpt) {
                    continue;
                }
                let pd = pdpte.frame();

                for pd_index in 0..ENTRIES {
                    let pde = table(pd).get(pd_index);
                    if !pde.is_present() || pde.is_huge(Level::Pd) {
                        continue;
                    }
                    let pt = pde.frame();

                    for pt_index in 0..ENTRIES {
                        let leaf = table(pt).get(pt_index);
                        if leaf.is_present() {
                            super::free(leaf.frame());
                        }
                    }
                    super::free(pt);
                }
                super::free(pd);
            }
            super::free(pdpt);
            // Cleared as it goes, so a second drop or a walk that somehow
            // revisits this finds nothing rather than freeing it twice.
            table(self.root).set(slot, Entry::EMPTY);
        }
    }

    /// A tree for a process: empty below, the kernel's above.
    ///
    /// The upper half is copied by *entry*, not by tree. All 256 slots point at
    /// the same PDPTs the kernel is using, so a mapping the kernel makes later
    /// appears in every process at once -- which is not an optimisation, it is
    /// the only version that is correct. A deep copy would fork the kernel's
    /// address space per process and the next `heap` growth would be visible in
    /// one of them.
    ///
    /// Sound because of two promises made earlier. Phase 6's, that a PML4 entry
    /// in the kernel's half is never *removed* -- a removal would leave every
    /// process pointing at a freed table. And `populate_kernel_half`'s, that
    /// one is never *added* either, so this snapshot cannot go stale.
    pub fn for_process() -> Result<Self, MapError> {
        let space = Self::new()?;
        let kernel = table(super::kernel_root_uncontended());
        let target = table(space.root);
        for slot in crate::layout::KERNEL_PML4_START..ENTRIES {
            target.set(slot, kernel.get(slot));
        }
        Ok(space)
    }

    /// Whether ring 3 could reach `addr` through this tree.
    ///
    /// Exactly what the CPU computes: the AND of `USER` across every level,
    /// false if any level is absent. Both directions are worth asserting and
    /// they are not the same assertion. That a user page answers `true` is the
    /// program working, which it would tell you by faulting. That a kernel page
    /// answers `false` is the security property, and nothing else reports it --
    /// a `USER` bit on an intermediate over the kernel's heap is invisible from
    /// the leaf, and `translate` reports the leaf.
    pub fn reachable_from_ring3(&self, addr: VirtAddr) -> bool {
        let mut frame = self.root;
        for level in [Level::Pml4, Level::Pdpt, Level::Pd] {
            let entry = table(frame).get(match level {
                Level::Pml4 => addr.pml4_index(),
                Level::Pdpt => addr.pdpt_index(),
                _ => addr.pd_index(),
            });
            if !entry.is_present() || !entry.is_user() {
                return false;
            }
            if entry.is_huge(level) {
                return true;
            }
            frame = entry.frame();
        }
        let leaf = table(frame).get(addr.pt_index());
        leaf.is_present() && leaf.is_user()
    }

    /// Intermediate entries in the kernel's half that carry `USER`. Should be 0.
    ///
    /// Not the same question as [`reachable_from_ring3`](Self::reachable_from_ring3),
    /// and the difference is why this exists. That one asks what the *CPU*
    /// computes, which is the AND over the whole walk including the leaf -- so
    /// a kernel leaf without `USER` answers "unreachable" no matter how
    /// permissive everything above it is, and a walk full of stray `USER` bits
    /// is invisible to it.
    ///
    /// Which makes the stray bits sound harmless, and they are not. They are
    /// the difference between one mistake and two: with the intermediates
    /// clean, a leaf accidentally mapped `USER` in the kernel's half is still
    /// unreachable. With them dirty, that single slip is a hole. This counts
    /// the layer that has no other symptom.
    pub fn user_intermediates_in_kernel_half(&self) -> usize {
        let mut found = 0;
        for slot in crate::layout::KERNEL_PML4_START..ENTRIES {
            let pml4e = table(self.root).get(slot);
            if !pml4e.is_present() {
                continue;
            }
            found += pml4e.is_user() as usize;

            for pdpt_index in 0..ENTRIES {
                let pdpte = table(pml4e.frame()).get(pdpt_index);
                if !pdpte.is_present() {
                    continue;
                }
                found += pdpte.is_user() as usize;
                if pdpte.is_huge(Level::Pdpt) {
                    continue;
                }

                for pd_index in 0..ENTRIES {
                    let pde = table(pdpte.frame()).get(pd_index);
                    if pde.is_present() && !pde.is_huge(Level::Pd) {
                        found += pde.is_user() as usize;
                    }
                }
            }
        }
        found
    }

    /// Whether this tree's kernel half is bit-identical to `other`'s.
    ///
    /// The whole check, and it is a stronger one than phase 3's pre-flight
    /// managed against the firmware's tables. There, the two trees were built
    /// by different code and could only be compared by walking addresses and
    /// asking whether each resolved the same way -- which covers the addresses
    /// you thought to ask about. Here the upper halves are meant to be the same
    /// 256 words, so comparing them says so exhaustively, in 256 loads.
    pub fn kernel_half_matches(&self, other: &Self) -> bool {
        let mine = table(self.root);
        let theirs = table(other.root);
        (crate::layout::KERNEL_PML4_START..ENTRIES).all(|slot| mine.get(slot) == theirs.get(slot))
    }

    /// Give every kernel PML4 slot a PDPT, whether anything uses it or not.
    ///
    /// So that [`for_process`](Self::for_process) can be a snapshot rather than
    /// a subscription. A slot that is empty when a process is created and
    /// filled afterwards would be filled only in the kernel's own tree; every
    /// process created before would have a hole where the kernel expected a
    /// mapping, and the fault would name an address that is plainly mapped when
    /// you go and look. Once every slot is present, a later mapping lands in a
    /// PDPT the processes already share, and the question does not arise.
    ///
    /// The cost is 256 frames, 1 MiB, against a structural guarantee. Cheaper
    /// alternatives exist -- resync on fault, or a generation counter -- and
    /// both trade a megabyte for a mechanism that has to be right.
    ///
    /// # Safety
    /// Call once, on a tree that is not yet live.
    unsafe fn populate_kernel_half(&mut self) -> Result<(), MapError> {
        let root = table(self.root);
        for slot in crate::layout::KERNEL_PML4_START..ENTRIES {
            if root.get(slot).is_present() {
                continue;
            }
            let frame = super::alloc().ok_or(MapError::OutOfMemory)?;
            root.set(slot, Entry::table(frame, false));
            self.tables += 1;
        }
        Ok(())
    }

    /// Describe an existing tree by the frame holding its PML4.
    ///
    /// Borrowed, not owned: dropping the result frees nothing, which is the
    /// whole reason `owned` exists. Reading a tree you did not build is only
    /// defensible when you know it is still there, and the two callers do --
    /// one names the kernel's own tree, which outlives everything, and the
    /// other is a self-test holding a process that has not been reaped.
    ///
    /// For inspecting a tree the kernel is not running on and does not own --
    /// a process's, after the scheduler has taken the `Process` that held it.
    /// `tables: 0` because this instance did not build any and must not report
    /// another's, which is the same reason [`active`](Self::active) says zero.
    ///
    /// # Safety
    /// `root` must hold a well-formed PML4 that is still allocated.
    pub unsafe fn at(root: Frame) -> Self {
        Self {
            root,
            tables: 0,
            owned: false,
        }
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
            owned: false,
        }
    }

    pub const fn root(&self) -> Frame {
        self.root
    }

    /// Page tables this instance currently holds.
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
        check_user_half(addr, flags);
        let pt = unsafe { self.page_table_for(page, flags.contains(Flags::USER))? };
        let index = addr.pt_index();
        if table(pt).get(index).is_present() {
            return Err(MapError::AlreadyMapped(page));
        }
        table(pt).set(
            index,
            Entry::leaf(frame, flags, caching, PageSize::Size4KiB),
        );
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
        check_canonical(addr)?;
        check_user_half(addr, flags);
        let large = PageSize::Size2MiB.bytes();
        if !addr.as_u64().is_multiple_of(large) {
            return Err(MapError::Misaligned(addr.as_u64()));
        }
        if !frame.start().as_u64().is_multiple_of(large) {
            return Err(MapError::Misaligned(frame.start().as_u64()));
        }

        let user = flags.contains(Flags::USER);
        let pdpt = self.next_table(self.root, addr.pml4_index(), Level::Pml4, page, user)?;
        let pd = self.next_table(pdpt, addr.pdpt_index(), Level::Pdpt, page, user)?;
        let index = addr.pd_index();
        if table(pd).get(index).is_present() {
            return Err(MapError::AlreadyMapped(page));
        }
        table(pd).set(
            index,
            Entry::leaf(frame, flags, caching, PageSize::Size2MiB),
        );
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
        let mut page = Page::containing(start);
        let mut offset = 0u64;
        while offset < len {
            let frame = Frame::containing(PhysAddr::new(phys.as_u64() + offset));
            unsafe { self.map(page, frame, flags, caching)? };
            page = page.offset(1);
            offset += Page::SIZE;
        }
        Ok((offset / Page::SIZE) as usize)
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

        check_user_half(page.start(), flags);

        // Splits if the page is currently covered by a 2 MiB leaf, so the entry
        // read back below is the 4 KiB one and its frame is this page's, not
        // the 2 MiB base `translate` would have reported.
        let pt = unsafe { self.page_table_for(page, flags.contains(Flags::USER))? };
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
        let mut page = Page::containing(start);
        let mut offset = 0u64;
        while offset < len {
            unsafe { self.protect(page, flags, caching)? };
            page = page.offset(1);
            offset += Page::SIZE;
        }
        Ok((offset / Page::SIZE) as usize)
    }

    /// Remove a 4 KiB mapping and hand back the frame it pointed at.
    ///
    /// The frame is returned rather than freed: unmapping and deallocating are
    /// different decisions, and the guard page below the kernel stack is an
    /// unmap whose frame was never ours.
    ///
    /// Intermediate tables *are* freed when they empty out, up to but never
    /// including the PML4. See the comment on the ordering below: which
    /// happens when is the part that matters.
    ///
    /// # Safety
    /// As [`map`](Self::map).
    pub unsafe fn unmap(&mut self, page: Page) -> Result<Frame, MapError> {
        let addr = page.start();
        check_canonical(addr)?;

        let entry = table(self.root).get(addr.pml4_index());
        if !entry.is_present() {
            return Err(MapError::NotMapped(page));
        }
        let pdpt = entry.frame();
        let entry = table(pdpt).get(addr.pdpt_index());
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

        let pt = entry.frame();
        let index = addr.pt_index();
        let leaf = table(pt).get(index);
        if !leaf.is_present() {
            return Err(MapError::NotMapped(page));
        }
        table(pt).set(index, Entry::EMPTY);

        // Clear every level that this just emptied, before flushing anything
        // and before giving a single frame back. The ordering is the whole
        // trap: the CPU caches *internal* nodes of the walk, not only leaves,
        // so a cached page-directory-pointer entry can still name a page
        // directory after that directory's entry has been cleared. Hand the
        // frame back inside that window and the allocator issues it as data
        // while a speculative walk is still reading it as a page table -- a
        // wild mapping, minutes later, in code with no connection to this.
        let mut emptied = [None; 2];
        let mut count = 0;
        if table(pt).is_empty() {
            table(pd).set(addr.pd_index(), Entry::EMPTY);
            emptied[count] = Some(pt);
            count += 1;

            if table(pd).is_empty() {
                table(pdpt).set(addr.pdpt_index(), Entry::EMPTY);
                emptied[count] = Some(pd);
                count += 1;
            }
        }

        // The unwind stops there. A PML4 entry, once added, is never removed --
        // an emptied page-directory-pointer table is 4 KiB kept per 512 GiB
        // region ever touched, and that is a cheap price for two things.
        //
        // The direct map is PML4 slot 256, and every table in this file is
        // reached *through* the direct map; a store that could clear that entry
        // is a store that could brick the mapper. And phase 7 gives each process
        // its own PML4 with the kernel's upper slots copied in. Adding a kernel
        // slot after that merely means an existing process cannot see the new
        // mapping. Removing one leaves every process pointing at a freed frame.
        // Those are not the same kind of wrong.

        // One `invlpg` covers the whole chain. The SDM defines it as
        // invalidating every paging-structure-cache entry that would be used to
        // translate this address, and the entries just cleared are exactly
        // that chain.
        unsafe { cpu::invlpg(addr.as_u64()) };

        for frame in emptied[..count].iter().flatten() {
            // An adopted space -- one built by `active()` from cr3 -- never
            // counted the tables it inherited, so it has nothing to subtract.
            // Loud rather than saturating: a count that went negative here
            // would mean the walk above freed something it did not allocate.
            assert!(
                self.tables > 0,
                "freed a page table from a space that never counted one",
            );
            self.tables -= 1;
            super::free(*frame);
        }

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
        // Whatever the 2 MiB leaf was reachable from, its 512 replacements are
        // reachable from too: this changes the granularity, not the meaning.
        let user = table(self.root).get(addr.pml4_index()).is_user();
        let pdpt = self.next_table(self.root, addr.pml4_index(), Level::Pml4, page, user)?;
        let pd = self.next_table(pdpt, addr.pdpt_index(), Level::Pdpt, page, user)?;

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
        table(pd).set(index, Entry::table(frame, flags.contains(Flags::USER)));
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
    unsafe fn page_table_for(&mut self, page: Page, user: bool) -> Result<Frame, MapError> {
        let addr = page.start();
        check_canonical(addr)?;
        let pdpt = self.next_table(self.root, addr.pml4_index(), Level::Pml4, page, user)?;
        let pd = self.next_table(pdpt, addr.pdpt_index(), Level::Pdpt, page, user)?;

        let entry = table(pd).get(addr.pd_index());
        if entry.is_present() && entry.is_huge(Level::Pd) {
            unsafe { self.split(page)? };
        }
        self.next_table(pd, addr.pd_index(), Level::Pd, page, user)
    }

    /// Follow an entry down a level, allocating the next table if it is absent.
    ///
    /// `page` is carried only so a failure can name the address that caused it;
    /// a bare "there is a huge page in the way" is not a diagnosis.
    ///
    /// `user` describes the leaf this walk is heading for, and applies the whole
    /// way down -- including to entries that already exist. Two user pages in
    /// the same 2 MiB region share a page table, and the first of them creates
    /// it; if the second could only create, never upgrade, then a supervisor
    /// mapping made first anywhere in the same region would leave every user
    /// page beneath it unreachable.
    fn next_table(
        &mut self,
        from: Frame,
        index: usize,
        level: Level,
        page: Page,
        user: bool,
    ) -> Result<Frame, MapError> {
        let existing = table(from).get(index);
        if existing.is_present() {
            if existing.is_huge(level) {
                return Err(match level {
                    Level::Pdpt => MapError::GiantPage(page),
                    _ => MapError::LargePage(page),
                });
            }

            if user && !existing.is_user() {
                let frame = existing.frame();
                table(from).set(index, Entry::table(frame, true));
                // The easy flush to lose. Nothing about the *leaf* changed, so
                // there is no instinct to invalidate -- but what the walker may
                // have cached is the old, non-user intermediate, and a
                // paging-structure cache hit on it faults a legitimate access.
                unsafe { cpu::invlpg(page.start().as_u64()) };
                return Ok(frame);
            }
            return Ok(existing.frame());
        }

        let frame = super::alloc().ok_or(MapError::OutOfMemory)?;
        table(from).set(index, Entry::table(frame, user));
        self.tables += 1;
        Ok(frame)
    }
}

/// The direct-map view of a table. Every walk in this file goes through here.
fn table(frame: Frame) -> &'static PageTable {
    unsafe { PageTable::at(frame) }
}

/// Put `root` in `cr3`, unless it is already there.
///
/// The comparison is not a micro-optimisation. Writing `cr3` flushes every
/// non-global TLB entry, and this runs on every context switch -- so between two
/// kernel tasks, an unconditional write would throw away the whole translation
/// cache for the kernel's own text and heap several hundred times a second, to
/// install the value that was already in the register.
///
/// # Safety
/// `root` must be a well-formed PML4 whose upper half is the kernel's, or the
/// instruction after this one is unmapped.
pub unsafe fn activate_root(root: Frame) {
    // cr3 carries flags in its low bits, so compare frames rather than words.
    if Frame::containing(PhysAddr::new(cpu::read_cr3())) != root {
        unsafe { cpu::write_cr3(root.start().as_u64()) };
    }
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

/// How far the direct map has to reach.
///
/// `boot_info.max_phys` is the bootloader's answer and normally the whole story.
/// It is treated as advisory and clamped upward anyway, because the failure mode
/// is asymmetric: too large costs one page directory per extra GiB, and too
/// small loses the framebuffer -- which sits at 2 GiB while RAM ends at 510 MiB,
/// so anything derived from "the top of RAM" drops it. The first `println!`
/// after the switch would then fault inside the framebuffer write, with the
/// console lock held, and produce no output at all.
fn direct_map_span(boot_info: &BootInfo) -> u64 {
    let mut span = boot_info.max_phys;

    let mut reach = |phys: u64, len: u64| span = span.max(phys + len);
    reach(framebuffer_start(boot_info), framebuffer_len(boot_info));
    reach(
        boot_info.regions_ptr - boot_info.physical_memory_offset,
        boot_info.regions_len * size_of::<MemoryRegion>() as u64,
    );
    reach(
        boot_info as *const BootInfo as u64 - boot_info.physical_memory_offset,
        size_of::<BootInfo>() as u64,
    );
    let (bitmap, bitmap_bytes) = super::bitmap_location();
    reach(bitmap.start().as_u64(), bitmap_bytes);

    span.next_multiple_of(PageSize::Size2MiB.bytes())
}

fn framebuffer_start(boot_info: &BootInfo) -> u64 {
    if !boot_info.framebuffer.is_present() {
        return 0;
    }
    boot_info.framebuffer.address - boot_info.physical_memory_offset
}

/// Bytes the framebuffer occupies.
///
/// `size` is what the firmware reported; `stride * height * 4` is what
/// `console::framebuffer` actually indexes. They agree here and need not.
fn framebuffer_len(boot_info: &BootInfo) -> u64 {
    let fb = &boot_info.framebuffer;
    if !fb.is_present() {
        return 0;
    }
    fb.size.max(fb.stride as u64 * fb.height as u64 * 4)
}

/// Lay out the address space the kernel wants to live in.
///
/// Deliberately built *inactive*: nothing here edits tables the CPU is walking,
/// so a half-finished tree is inert rather than fatal, and the whole thing
/// becomes live in one store to `cr3` or not at all.
fn build_kernel(boot_info: &BootInfo, live: &AddressSpace) -> Result<AddressSpace, MapError> {
    let mut space = AddressSpace::new()?;
    let span = direct_map_span(boot_info);
    let large = PageSize::Size2MiB.bytes();

    // 1. No identity map. The bootloader needs one -- the instruction after its
    //    `mov cr3` still runs from a low, firmware-chosen address -- but the
    //    kernel has been executing entirely in the higher half since its first
    //    instruction, and the pre-flight below is what proves it.
    //
    //    Its absence is also the last piece of W^X. The identity map was the
    //    one mapping that was both writable and executable, and it covered
    //    every byte of RAM, the kernel's own text included.

    // 2. The direct map. Write-back everywhere except the framebuffer, which is
    //    MMIO and gets the same uncached treatment the bootloader gave it.
    //    Deciding the memory type inside the loop keeps it in one place; phase
    //    3's PAT commit changes this line and nothing else.
    let fb_start = framebuffer_start(boot_info) & !(large - 1);
    let fb_end =
        (framebuffer_start(boot_info) + framebuffer_len(boot_info)).next_multiple_of(large);
    let mut offset = 0u64;
    while offset < span {
        let caching = if framebuffer_len(boot_info) != 0 && (fb_start..fb_end).contains(&offset) {
            Caching::Uncached
        } else {
            Caching::WriteBack
        };
        unsafe {
            space.map_large(
                Page::containing_large(VirtAddr::new(boot_info.physical_memory_offset + offset)),
                Frame::containing(PhysAddr::new(offset)),
                Flags::WRITABLE,
                caching,
            )?
        };
        offset += large;
    }

    // 3. The image, one 4 KiB range per section, so the linker script's
    //    permission split survives into tables the kernel wrote rather than only
    //    into tables it was handed.
    for section in crate::layout::sections() {
        let mut flags = Flags::NONE;
        if section.writable {
            flags = flags | Flags::WRITABLE;
        }
        if section.executable {
            flags = flags | Flags::EXECUTABLE;
        }
        let phys =
            boot_info.kernel_phys_base + (section.start.as_u64() - boot_info.kernel_virt_base);
        unsafe {
            space.map_range(
                section.start,
                PhysAddr::new(phys),
                section.len(),
                flags,
                Caching::WriteBack,
            )?
        };
    }

    // 4. The stack, and nothing below it. Its physical frames are not in the
    //    handoff, so they come from asking the tables we are still running on --
    //    which is `translate` doing real work rather than being tested.
    let (low, high) = boot_info.kernel_stack_range();
    let mut virt = low;
    while virt < high {
        let page = Page::containing(VirtAddr::new(virt));
        let frame = live
            .translate(page.start())
            .ok_or(MapError::NotMapped(page))?
            .frame;
        unsafe { space.map(page, frame, Flags::WRITABLE, Caching::WriteBack)? };
        virt += Page::SIZE;
    }

    // 5. The image is still writable through its direct-map alias, because the
    //    direct map is one flat writable range over all of RAM. W^X holds --
    //    the direct map is NX and the image mapping is split by permission --
    //    but a writable alias of the kernel's own text defeats every permission
    //    the image mapping sets, so this closes it.
    //
    //    The whole image, not just text and rodata: nothing writes to kernel
    //    frames through the direct map, since `.data` and `.bss` are reached
    //    through the higher-half mapping, and the whole range is simpler and
    //    strictly stronger than a boundary.
    //
    //    This is also the first thing that splits a 2 MiB page in anger. The
    //    image is 4 KiB aligned and 92 KiB long, so both ends land inside a
    //    2 MiB direct-map page and both of them have to come apart.
    let image_phys = PhysAddr::new(boot_info.kernel_phys_base);
    unsafe {
        space.protect_range(
            VirtAddr::from_phys(image_phys),
            boot_info.kernel_size,
            Flags::NONE,
            Caching::WriteBack,
        )?
    };

    // 6. The framebuffer, write-combining rather than uncached.
    //
    //    WC is the only PAT type that can override an MTRR `UC` region --
    //    WB, WT and UC- all collapse back to UC there -- which is why `PWT` and
    //    `PCD` on their own cannot do this and the PAT has to be reprogrammed.
    //
    //    At 4 KiB, so the exact framebuffer bytes become WC and not a 2 MiB
    //    rounding of them. The bootloader rounded, and said so; it had no
    //    splitting to do better with. Write-combining ordinary RAM is legal but
    //    weakly ordered and slow, and there is no reason to accept it here.
    if boot_info.framebuffer.is_present() {
        unsafe {
            space.protect_range(
                VirtAddr::new(boot_info.framebuffer.address),
                framebuffer_len(boot_info),
                Flags::WRITABLE,
                Caching::WriteCombining,
            )?
        };
    }

    Ok(space)
}

/// A translation, or the absence of one, in the form a failure wants to read in.
struct Resolved(Option<Translation>);

impl fmt::Display for Resolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(t) => write!(f, "{:#018x}", t.phys.as_u64()),
            None => f.write_str("unmapped"),
        }
    }
}

/// A range the kernel cannot survive losing, and whether it should be mapped.
struct Requirement {
    name: &'static str,
    start: VirtAddr,
    len: u64,
    mapped: bool,
}

/// Prove the new address space is safe to switch to, before switching to it.
///
/// Every range below is translated through both trees and required to give the
/// same physical address. Comparing against the live tables rather than against
/// hand-written expectations is what makes this worth writing: there is nothing
/// to get out of date, and "these two agree everywhere it matters" is exactly
/// the claim `mov cr3` is about to bet the machine on.
///
/// It is also the proof that dropping the identity map is safe. Everything in
/// the list is a higher-half address; if they all still resolve, nothing that
/// matters was reaching memory through a low one.
///
/// Without this, a missing mapping is a triple fault on the next instruction
/// fetch: no output, no backtrace, and `-no-reboot` turns it into a QEMU exit
/// status of 0. With it, it is a panic that names the range.
fn preflight(new: &AddressSpace, live: &AddressSpace, boot_info: &BootInfo) -> bool {
    let (stack_low, stack_high) = boot_info.kernel_stack_range();
    let (bitmap, bitmap_bytes) = super::bitmap_location();
    let rsp = cpu::read_rsp();

    let sections = crate::layout::sections();
    // A fixed array because this runs before there is a heap -- and because a
    // pre-flight that allocated could fail for a reason unrelated to the thing
    // it is checking. The assert is the price: adding a twelfth requirement
    // without growing this would silently stop checking one of them, and the
    // whole point of the list is that nothing on it goes unchecked.
    let mut requirements = [const { None }; 16];
    let mut count = 0;
    let mut require = |name, start: VirtAddr, len| {
        assert!(
            count < requirements.len(),
            "preflight has more requirements than room for them"
        );
        requirements[count] = Some(Requirement {
            name,
            start,
            len,
            mapped: true,
        });
        count += 1;
    };

    for section in &sections {
        require(section.name, section.start, section.len());
    }
    require("stack", VirtAddr::new(stack_low), stack_high - stack_low);
    // The stack is in the list above, but the pointer we are standing on gets
    // its own line: it is the one address where being wrong is unrecoverable
    // rather than merely fatal.
    require("rsp", VirtAddr::new(rsp), 1);
    require(
        "boot info",
        VirtAddr::new(boot_info as *const BootInfo as u64),
        size_of::<BootInfo>() as u64,
    );
    require(
        "regions",
        VirtAddr::new(boot_info.regions_ptr),
        boot_info.regions_len * size_of::<MemoryRegion>() as u64,
    );
    require(
        "frame bitmap",
        VirtAddr::from_phys(bitmap.start()),
        bitmap_bytes,
    );
    if boot_info.framebuffer.is_present() {
        require(
            "framebuffer",
            VirtAddr::new(boot_info.framebuffer.address),
            framebuffer_len(boot_info),
        );
    }
    // The tree has to be able to see itself: every later `map` reaches these
    // tables through the direct map, so a direct map that does not cover them
    // is a kernel that can never map anything again.
    require(
        "the new pml4",
        VirtAddr::from_phys(new.root().start()),
        Page::SIZE,
    );

    // And one range that must *not* be mapped.
    assert!(
        count < requirements.len(),
        "preflight has more requirements than room for them"
    );
    requirements[count] = Some(Requirement {
        name: "stack guard",
        start: VirtAddr::new(stack_low - Page::SIZE),
        len: Page::SIZE,
        mapped: false,
    });
    count += 1;

    let mut ok = true;
    for requirement in requirements[..count].iter().flatten() {
        let mut offset = 0u64;
        while offset < requirement.len {
            let addr = VirtAddr::new(requirement.start.as_u64() + offset);
            let want = live.translate(addr);
            let got = new.translate(addr);

            let agrees = match (requirement.mapped, want, got) {
                (true, Some(want), Some(got)) => want.phys.as_u64() == got.phys.as_u64(),
                (false, _, None) => true,
                _ => false,
            };
            if !agrees {
                println!(
                    "  preflight: {} at {:#018x}: was {}, would be {}",
                    requirement.name,
                    addr.as_u64(),
                    Resolved(want),
                    Resolved(got),
                );
                ok = false;
            }
            offset += Page::SIZE;
        }
    }

    ok
}

/// Build the kernel's own address space and move onto it.
///
/// # Safety
/// Call once, from `kmain`, after `memory::init` -- the tables come from the
/// frame allocator -- and after `arch::x86_64::init`, so that a bug in the
/// walker is a page-fault dump rather than a triple fault. The same argument
/// phase 2 made for the allocator, one level up.
pub unsafe fn init(boot_info: &BootInfo) {
    let live = unsafe { AddressSpace::active() };
    let mut space = match build_kernel(boot_info, &live) {
        Ok(space) => space,
        Err(error) => panic!("could not build the kernel address space: {error:?}"),
    };

    // After the build and before the pre-flight, so the check runs against the
    // tree that will actually be activated. Adds no mapping -- only tables --
    // so nothing the pre-flight looks for can change.
    if let Err(error) = unsafe { space.populate_kernel_half() } {
        panic!("could not fill in the kernel's pml4 slots: {error:?}");
    }

    if !preflight(&space, &live, boot_info) {
        panic!("the kernel address space is missing something it cannot lose");
    }

    // These two lines are here rather than in `report.rs` on purpose: if the
    // machine dies in between them, the last thing on the serial port locates
    // the fault to a single instruction.
    println!(
        "  switching to pml4 {:#018x} ({} table frames)",
        space.root().start().as_u64(),
        space.tables(),
    );
    unsafe { space.activate() };
    println!("  on the kernel's own tables");

    super::publish_kernel_space(space);
}
