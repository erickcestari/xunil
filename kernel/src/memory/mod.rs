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

use xnuil_boot_info::{BootInfo, MemoryKind};

pub use addr::{Frame, Page, VirtAddr};
pub use frame::Stats;

use crate::sync::SpinLock;
use frame::BitmapAllocator;
use paging::{AddressSpace, MapError, Translation};
use table::{Caching, Flags};

static ALLOCATOR: SpinLock<Option<BitmapAllocator>> = SpinLock::new(None);

/// The address space the kernel built for itself, published by `paging::init`
/// once the CPU is actually on it.
///
/// Locked after `ALLOCATOR` is *not* an option: see the lock-order note in
/// `paging`. Mapping allocates, so this lock is taken first and always.
static KERNEL_SPACE: SpinLock<Option<AddressSpace>> = SpinLock::new(None);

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
/// `MemoryKind::BootInfo` is deliberately *not* in this list. It holds the
/// `BootInfo` and the region array that this very function is iterating, and
/// releasing a frame does not zero it -- so the loop would survive, and the
/// corruption would arrive later from an unrelated `alloc`. Those frames come
/// back in phase 4, once there is a heap to copy the map into.
pub fn reclaim(boot_info: &BootInfo) -> usize {
    assert_eq!(
        kernel_root(),
        Frame::containing(addr::PhysAddr::new(crate::arch::x86_64::cpu::read_cr3())),
        "reclaim before the kernel owns cr3",
    );

    let regions = unsafe { boot_info.regions() };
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

/// Hand the finished address space over to the module, once it is live.
///
/// Private to the crate and called exactly once, from `paging::init`. Taking
/// the lock only at the end is deliberate: the build and the pre-flight are the
/// slow parts and neither needs it.
fn publish_kernel_space(space: AddressSpace) {
    *KERNEL_SPACE.lock() = Some(space);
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
