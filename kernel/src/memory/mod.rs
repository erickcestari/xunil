//! Physical memory.
//!
//! The public surface is module-level functions that take the allocator lock and
//! drop it before returning, never handing out a guard. That is the same
//! discipline `crate::console` adopted after phase 1, where holding the console
//! guard across a `println!` deadlocked the kernel against itself. An allocator
//! is even easier to make that mistake with, because the natural thing to do
//! while holding it is print about what it just did.

pub mod addr;
pub mod frame;
pub mod paging;
pub mod table;

use xnuil_boot_info::{BootInfo, MemoryKind, MemoryRegion};

pub use addr::{Frame, Page, PhysAddr, VirtAddr};
pub use frame::Stats;

use core::sync::atomic::{AtomicU64, Ordering};

use crate::sync::IrqSpinLock;
use frame::BitmapAllocator;
use paging::{AddressSpace, MapError, Translation};
use table::{Caching, Flags};

static ALLOCATOR: IrqSpinLock<Option<BitmapAllocator>> = IrqSpinLock::new(None);

/// The address space the kernel built for itself, published by `paging::init`
/// once the CPU is actually on it.
///
/// Locked after `ALLOCATOR` is *not* an option: see the lock-order note in
/// `paging`. Mapping allocates, so this lock is taken first and always.
static KERNEL_SPACE: IrqSpinLock<Option<AddressSpace>> = IrqSpinLock::new(None);

/// Build the frame allocator from the bootloader's memory map.
///
/// # Safety
/// Call once, after `arch::x86_64::init`, with `boot_info` already validated.
/// The ordering is deliberate: an allocator bug before there is an IDT is a
/// triple fault and a silent reboot, and after it is a register dump.
pub unsafe fn init(boot_info: &BootInfo) {
    // Before anything can describe a page, work out what this CPU can say about
    // one. See `paging::init_features` for why this is not inherited.
    unsafe { paging::init_features() };

    let regions = unsafe { boot_info.regions() };
    let allocator =
        unsafe { BitmapAllocator::new(regions) }.expect("no usable memory to allocate from");
    *ALLOCATOR.lock() = Some(allocator);
}

/// Panics if [`init`] has not run. A missing init should be loud rather than
/// looking like an out-of-memory condition forever.
fn with<R>(f: impl FnOnce(&mut BitmapAllocator) -> R) -> R {
    let mut guard = ALLOCATOR.lock();
    let allocator = guard.as_mut().expect("frame allocator used before init");
    f(allocator)
}

/// Take one zeroed frame, or `None` when physical memory is exhausted.
pub fn alloc() -> Option<Frame> {
    with(BitmapAllocator::alloc)
}

/// Give a frame back. Panics on a double free or an out-of-range frame.
pub fn free(frame: Frame) {
    with(|allocator| allocator.free(frame));
}

pub fn is_free(frame: Frame) -> bool {
    with(|allocator| allocator.is_free(frame))
}

pub fn stats() -> Stats {
    with(|allocator| allocator.stats())
}

/// Where the bitmap placed itself, as `(start, byte length)`.
pub fn bitmap_location() -> (Frame, u64) {
    with(|allocator| allocator.bitmap_location())
}

/// Give back the memory the boot process was using and is not any more.
///
/// Returns the frames recovered. Safe to call only once the kernel is off the
/// bootloader's page tables, and freeing the tables `cr3` still points at is
/// not a bug that reports itself -- so it is checked twice rather than trusted.
/// Calling this before `paging::init` cannot get past `kernel_root`, and
/// calling it after something else moved `cr3` cannot get past the assert.
///
/// `MemoryKind::BootInfo` is not in this list; [`reclaim_handoff`] is where
/// that goes, once the caller has stopped reading it.
///
/// `regions` is the kernel's own copy, not the bootloader's array. That is what
/// makes the phase 3 bug unwriteable rather than merely fixed: the list being
/// iterated is on the heap, and the memory being freed is what it was copied
/// out of.
pub fn reclaim(regions: &[MemoryRegion]) -> usize {
    assert_eq!(
        kernel_root(),
        Frame::containing(addr::PhysAddr::new(crate::arch::x86_64::cpu::read_cr3())),
        "reclaim before the kernel owns cr3",
    );

    let recovered = with(|allocator| {
        allocator.reclaim(regions, MemoryKind::Bootloader)
            + allocator.reclaim(regions, MemoryKind::PageTables)
    });

    // The tables we are standing on came out of the allocator and must not have
    // been in either range.
    assert!(
        !is_free(kernel_root()),
        "the reclaim freed the kernel's own pml4",
    );
    recovered
}

/// Give back the memory the handoff itself arrived in.
///
/// Separate from [`reclaim`] because it is a different claim. That one says the
/// bootloader is finished with; this one says *the kernel* is finished
/// reading, which no amount of inspecting the memory map can establish. See
/// `crate::machine`, and the `bring_up` / `run` split that makes it true.
///
/// A stale read afterwards does not fault. Releasing a frame only clears a bit,
/// so the struct is still sitting there, still correct, until something else
/// allocates it -- and once that happens `regions_len` reads as zero and the
/// kernel decides the machine has no memory map rather than crashing.
pub fn reclaim_handoff(regions: &[MemoryRegion]) -> usize {
    let recovered = with(|allocator| allocator.reclaim(regions, MemoryKind::BootInfo));

    // `regions` is a `Vec` on the heap, and the heap is mapped out of frames
    // this allocator handed out. A region list that mislabelled one of them
    // would have just freed the memory this slice lives in.
    let heap = translate(crate::layout::HEAP_BASE).expect("the heap is not mapped");
    assert!(
        !is_free(heap.frame),
        "the handoff reclaim freed a frame the heap is using",
    );
    recovered
}

/// Hand the finished address space over to the module, once it is live.
///
/// Private to the crate and called exactly once, from `paging::init`. Taking
/// the lock only at the end is deliberate: the build and the pre-flight are the
/// slow parts and neither needs it.
fn publish_kernel_space(space: AddressSpace) {
    KERNEL_ROOT.store(space.root().start().as_u64(), Ordering::Relaxed);
    *KERNEL_SPACE.lock() = Some(space);
}

/// [`kernel_root`] without the lock. Zero until `paging::init` has finished.
///
/// A cached copy of one immutable field, not a second source of truth: the
/// kernel's PML4 frame is chosen once and never moves. It exists because the
/// scheduler needs it while holding its own lock, and `KERNEL_SPACE` under
/// `SCHEDULER` would invent a lock order this kernel has so far managed without
/// -- for a value that cannot change.
static KERNEL_ROOT: AtomicU64 = AtomicU64::new(0);

/// The kernel's PML4 frame, readable from anywhere, including a handler.
pub fn kernel_root_uncontended() -> Frame {
    let root = KERNEL_ROOT.load(Ordering::Relaxed);
    debug_assert!(root != 0, "kernel root read before paging::init");
    Frame::containing(PhysAddr::new(root))
}

/// Panics if paging has not been initialised, for the same reason [`with`] does.
fn with_space<R>(f: impl FnOnce(&mut AddressSpace) -> R) -> R {
    let mut guard = KERNEL_SPACE.lock();
    let space = guard.as_mut().expect("address space used before init");
    f(space)
}

/// What `addr` resolves to, or `None` if nothing maps it.
pub fn translate(addr: VirtAddr) -> Option<Translation> {
    with_space(|space| space.translate(addr))
}

/// The frame holding the kernel's PML4. Should equal `cr3`.
pub fn kernel_root() -> Frame {
    with_space(|space| space.root())
}

/// Page tables the kernel currently holds. Falls as well as rises: an unmap
/// that empties a table hands it back.
pub fn table_frames() -> usize {
    with_space(|space| space.tables())
}

/// # Safety
/// Changes what an address means; see [`paging::AddressSpace::map`].
pub unsafe fn map(
    page: Page,
    frame: Frame,
    flags: Flags,
    caching: Caching,
) -> Result<(), MapError> {
    with_space(|space| unsafe { space.map(page, frame, flags, caching) })
}

/// Map `count` fresh pages starting at `start`, one frame each.
///
/// Not expressible as `AddressSpace::map_range`, which walks a single physical
/// base linearly: [`alloc`] hands out one frame at a time and makes no promise
/// they are adjacent, so a contiguous *virtual* run is backed by scattered
/// frames. Nor as a loop over [`map`], which would retake `KERNEL_SPACE` for
/// every page -- 4096 times, for the kernel heap.
///
/// Transactional, unlike `map_range`: a failure part-way unmaps and frees
/// everything it already did, so the caller is never handed a half-built
/// region it has no way to describe.
///
/// # Safety
/// Changes what a whole range of addresses means; see
/// [`paging::AddressSpace::map`].
pub unsafe fn map_pages(
    start: Page,
    count: usize,
    flags: Flags,
    caching: Caching,
) -> Result<(), MapError> {
    with_space(|space| {
        for index in 0..count {
            let page = start.offset(index as u64);
            let outcome = alloc()
                .ok_or(MapError::OutOfMemory)
                .and_then(|frame| unsafe { space.map(page, frame, flags, caching) }.map(|_| frame));

            if let Err(error) = outcome {
                // Unwind what this call did, and only what this call did.
                for done in 0..index {
                    let page = start.offset(done as u64);
                    if let Ok(frame) = unsafe { space.unmap(page) } {
                        free(frame);
                    }
                }
                return Err(error);
            }
        }
        Ok(())
    })
}

/// # Safety
/// See [`paging::AddressSpace::protect`].
pub unsafe fn protect(page: Page, flags: Flags, caching: Caching) -> Result<(), MapError> {
    with_space(|space| unsafe { space.protect(page, flags, caching) })
}

/// # Safety
/// See [`paging::AddressSpace::unmap`].
pub unsafe fn unmap(page: Page) -> Result<Frame, MapError> {
    with_space(|space| unsafe { space.unmap(page) })
}

/// Undo a [`map_pages`], freeing every frame it handed out.
///
/// The counterpart, and it takes `KERNEL_SPACE` once for the whole run for the
/// same reason that one does: 4096 pages of heap would otherwise be 4096
/// acquisitions.
///
/// Best effort by design. A page that is already unmapped is not an error worth
/// propagating -- the only caller is tearing something down, and stopping half
/// way would leave a range that is neither mapped nor free and no way to name
/// what is left. Returns how many frames actually came back, which is the number
/// worth checking against.
///
/// # Safety
/// Nothing may be using the range. Freeing a task's stack while it is standing
/// on it is the mistake this exists to make possible.
pub unsafe fn unmap_pages(start: Page, count: usize) -> usize {
    with_space(|space| {
        let mut freed = 0;
        for index in 0..count {
            let page = start.offset(index as u64);
            if let Ok(frame) = unsafe { space.unmap(page) } {
                free(frame);
                freed += 1;
            }
        }
        freed
    })
}
