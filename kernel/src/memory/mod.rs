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

use xnuil_boot_info::BootInfo;

pub use addr::{Frame, Page, PhysAddr, VirtAddr};
pub use frame::Stats;

use crate::sync::SpinLock;
use frame::BitmapAllocator;

static ALLOCATOR: SpinLock<Option<BitmapAllocator>> = SpinLock::new(None);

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
