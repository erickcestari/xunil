//! Loading a program into an address space of its own.
//!
//! The kernel's side of the boundary phase 7 introduces. Everything here builds
//! mappings that ring 3 will be allowed to use, which makes it the one module
//! where a mistake is quiet: a page mapped too permissively does not fault, does
//! not corrupt anything, and does not print.
//!
//! # Why the bytes are written through the direct map
//!
//! The obvious way to fill a program's pages is to map them, switch `cr3`, and
//! copy. This does not: it allocates a frame, maps it into the *process's* tree,
//! and then writes the bytes at `frame + PHYSICAL_MEMORY_OFFSET` -- an address
//! that means the same thing in every address space, including the one the
//! kernel is standing in.
//!
//! Which means loading never runs on the tree being built. A half-built process
//! tree is never live, so a mistake in it cannot take the kernel down with it,
//! and there is no window where `cr3` points at something incomplete.

use xnuil_elf::Segment;

use crate::layout;
use crate::memory::paging::{AddressSpace, MapError};
use crate::memory::table::{Caching, Flags};
use crate::memory::{self, Frame, Page, VirtAddr};

/// Where a user stack goes and how big it is.
///
/// Top of the lower half rather than just above the program, so the gap between
/// the two is enormous and unmapped: a stack that overflows walks into 128 TiB
/// of nothing rather than into `.bss`. There is no guard page because there is
/// nothing to guard against -- the whole region below is already absent.
const USER_STACK_TOP: u64 = 0x0000_7fff_ffff_f000;
const USER_STACK_SIZE: u64 = 64 * 1024;

// Variants carry context that is read through `Debug` on the failure path.
#[allow(dead_code)]
#[derive(Debug)]
pub enum LoadError {
    /// The bytes are not an ELF this kernel can run.
    Parse(xnuil_elf::Error),
    /// Out of frames, or the address space rejected a mapping.
    Map(MapError),
    /// A segment asks to be both writable and executable.
    WriteExecute(u64),
    /// A segment is outside the half of the address space userspace owns.
    NotUserSpace(u64),
    /// The finished tree failed a check. The string names which.
    Preflight(&'static str),
}

impl From<MapError> for LoadError {
    fn from(error: MapError) -> Self {
        Self::Map(error)
    }
}

/// A loaded program: its tree, where to start it, and where its stack is.
pub struct Process {
    pub space: AddressSpace,
    pub entry: u64,
    pub stack_top: u64,
}

impl Process {
    /// Parse `image` and lay it out in a fresh address space.
    pub fn load(image: &[u8]) -> Result<Self, LoadError> {
        let parsed = xnuil_elf::parse(image).map_err(LoadError::Parse)?;
        let mut space = AddressSpace::for_process()?;

        for segment in parsed.segments() {
            place(&mut space, image, segment)?;
        }
        map_stack(&mut space)?;

        let process = Self {
            space,
            entry: parsed.entry,
            stack_top: USER_STACK_TOP,
        };
        process.preflight()?;
        Ok(process)
    }

    /// Ask the finished tree the questions ring 3 is about to ask it.
    ///
    /// The same idea as phase 3's pre-flight against the firmware's tables, for
    /// the same reason: check before switching, because after switching the
    /// thing that would report the problem is the thing that is broken. What is
    /// different here is which way the checks point. Phase 3 asked "is
    /// everything I need still mapped"; two of these ask the opposite, "is
    /// something reachable that must not be" -- and that one has no symptom at
    /// all. A `USER` bit over the kernel's heap does not fault, does not
    /// corrupt, and does not print.
    fn preflight(&self) -> Result<(), LoadError> {
        // Standing on the kernel's own tree, so `kernel_root` is what to compare
        // against. It used to be `AddressSpace::active()`, which read `cr3` and
        // was the same thing only because every caller was a kernel task. A
        // ring-3 shell asking the kernel to load a program made that quietly
        // false: `cr3` is then the *caller's* tree, and this compared two
        // process trees against each other and passed for the wrong reason.
        let kernel = unsafe { AddressSpace::at(memory::kernel_root()) };
        if !self.space.kernel_half_matches(&kernel) {
            return Err(LoadError::Preflight("the kernel half did not copy"));
        }

        // One walk, whose answers are also what `placement` hands out. Two
        // walks would be two chances to disagree about what was checked.
        let answers = self.reachability();
        if !answers.program {
            return Err(LoadError::Preflight(
                "the program is not reachable from ring 3",
            ));
        }
        // The only check here with no other symptom at all. Everything else has
        // a failure mode that eventually shows up as a fault; a stray `USER` bit
        // over the kernel's half simply works, for ring 3.
        if answers.strays != 0 {
            return Err(LoadError::Preflight("a kernel intermediate carries USER"));
        }
        if !answers.kernel_hidden {
            return Err(LoadError::Preflight("the kernel is reachable from ring 3"));
        }
        Ok(())
    }

    /// The facts about a process that outlive the `Process` itself.
    ///
    /// Taken before the scheduler takes ownership, because after that the tree
    /// is inside a `Task` inside a locked `Vec` -- and the boot report and the
    /// self-tests both want to look at it without taking the scheduler's lock
    /// to do so. Everything here is `Copy`, so nothing about the process's
    /// lifetime is implied by holding one.
    pub fn placement(&self) -> Placement {
        Placement {
            root: self.space.root(),
            entry: self.entry,
            stack_top: self.stack_top,
            reachable: self.reachability(),
        }
    }

    /// Ask the tree the questions, and keep the answers.
    ///
    /// Shared with [`preflight`](Self::preflight), so what a boot refuses to run
    /// and what a test asserts on are the same walk rather than two that agree
    /// by coincidence.
    fn reachability(&self) -> Reachability {
        Reachability {
            program: [self.entry, self.stack_top - 8]
                .iter()
                .all(|&addr| self.space.reachable_from_ring3(VirtAddr::new(addr))),
            kernel_hidden: ![
                0,
                layout::HEAP_BASE.as_u64(),
                layout::kernel().0.as_u64(),
                xnuil_boot_info::PHYSICAL_MEMORY_OFFSET,
            ]
            .iter()
            .any(|&addr| self.space.reachable_from_ring3(VirtAddr::new(addr))),
            strays: self.space.user_intermediates_in_kernel_half(),
        }
    }

    /// Where the program's own pages live, for the boot report.
    pub fn span(image: &[u8]) -> Option<(u64, u64)> {
        let parsed = xnuil_elf::parse(image).ok()?;
        Some((parsed.virt_base, parsed.virt_base + parsed.size))
    }
}

/// A process's tree and entry point, without the process.
#[derive(Clone, Copy)]
pub struct Placement {
    pub root: Frame,
    pub entry: u64,
    pub stack_top: u64,

    /// What the tree answered when it was asked, at load time.
    ///
    /// Recorded rather than left to be re-walked, and that is a change phase 10
    /// forced. This used to hand out an `AddressSpace` and let a caller walk the
    /// live tables; the doc said "the process must not have been torn down" and
    /// nothing enforced it, which was fine while nothing was ever torn down.
    /// Now the reaper frees the tree the moment the program exits, and the one
    /// caller -- a self-test asserting on what ring 3 could reach -- runs
    /// *after* it has. That is a use-after-free with a snapshot as the only
    /// sound answer.
    ///
    /// It is weaker than a live walk, and worth saying so: it asserts what was
    /// true when the tree was built rather than what is true now. Nothing writes
    /// to those tables afterwards, so the two agreed until the tree stopped
    /// existing.
    pub reachable: Reachability,
}

/// The questions `preflight` asks, and the answers it got.
#[derive(Clone, Copy, Default)]
pub struct Reachability {
    /// The entry point and the stack were reachable from ring 3.
    pub program: bool,
    /// The kernel's heap, image and direct map, and a null pointer, were not.
    pub kernel_hidden: bool,
    /// Intermediates in the kernel's half carrying `USER`. Should be zero.
    pub strays: usize,
}

/// Map one segment's pages and fill them from the file.
fn place(space: &mut AddressSpace, image: &[u8], segment: &Segment) -> Result<(), LoadError> {
    // Checked here rather than trusted from the linker script, because the
    // linker script is not what will be running: a program built somewhere else
    // reaches this function too. Phase 9 makes that literally true.
    if segment.writable() && segment.executable() {
        return Err(LoadError::WriteExecute(segment.virt_start));
    }
    if !is_user_range(segment.virt_start, segment.virt_end) {
        return Err(LoadError::NotUserSpace(segment.virt_start));
    }

    let mut flags = Flags::USER;
    if segment.writable() {
        flags = flags.union(Flags::WRITABLE);
    }
    if segment.executable() {
        flags = flags.union(Flags::EXECUTABLE);
    }

    let mut copied = 0u64;
    let mut addr = segment.virt_start;
    while addr < segment.virt_end {
        let frame = memory::alloc().ok_or(MapError::OutOfMemory)?;

        // Fill before mapping. The order does not matter for correctness --
        // nothing is running in this tree -- but it means a failure part-way
        // leaves a frame that was never reachable rather than one that was.
        copied += fill(frame, addr, image, segment, copied);

        unsafe {
            space.map(
                Page::containing(VirtAddr::new(addr)),
                frame,
                flags,
                Caching::WriteBack,
            )?
        };
        addr += Page::SIZE;
    }
    Ok(())
}

/// Copy this page's share of the segment's file bytes into `frame`.
///
/// Returns how many were copied, which the caller carries forward: the file
/// bytes are contiguous in the file and contiguous in memory, but the first page
/// may start part-way in -- `virt_start` is rounded down to a page boundary and
/// `virt_addr` is not.
fn fill(frame: Frame, page_addr: u64, image: &[u8], segment: &Segment, copied: u64) -> u64 {
    let file_bytes_start = segment.virt_addr;
    let file_bytes_end = segment.virt_addr + segment.file_size;

    let page_end = page_addr + Page::SIZE;
    let start = page_addr.max(file_bytes_start);
    let end = page_end.min(file_bytes_end);
    if start >= end {
        // Entirely `.bss`, or entirely before the file bytes begin. Frames come
        // back zeroed, so there is nothing to do and nothing to clear.
        return 0;
    }

    let offset = (segment.file_offset + copied) as usize;
    let len = (end - start) as usize;
    let destination = unsafe {
        frame
            .start()
            .as_mut_ptr::<u8>()
            .add((start - page_addr) as usize)
    };
    unsafe { core::ptr::copy_nonoverlapping(image[offset..].as_ptr(), destination, len) };
    len as u64
}

/// Give the process a stack: writable, NX, and reachable from ring 3.
fn map_stack(space: &mut AddressSpace) -> Result<(), LoadError> {
    let base = USER_STACK_TOP - USER_STACK_SIZE;
    let mut addr = base;
    while addr < USER_STACK_TOP {
        let frame = memory::alloc().ok_or(MapError::OutOfMemory)?;
        unsafe {
            space.map(
                Page::containing(VirtAddr::new(addr)),
                frame,
                Flags::USER.union(Flags::WRITABLE),
                Caching::WriteBack,
            )?
        };
        addr += Page::SIZE;
    }
    Ok(())
}

/// Whether a whole range is in the half of the address space ring 3 owns.
fn is_user_range(start: u64, end: u64) -> bool {
    let top = (layout::KERNEL_PML4_START as u64) << 39;
    start < end && end <= top
}
