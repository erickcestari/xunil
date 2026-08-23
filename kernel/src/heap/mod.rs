//! The kernel heap.
//!
//! One fixed region, mapped once, never grown. That is a deliberate limitation
//! and it buys the property that matters most here: **the allocator is a leaf**.
//! After `init` it takes its own lock, walks its own bookkeeping, and calls
//! nothing -- not the mapper, not the frame allocator. There is no lock order
//! to state and no way for an allocation to end up waiting on a page table.
//!
//! Growing on demand would make the order `HEAP -> KERNEL_SPACE -> ALLOCATOR`,
//! three deep, and phase 5 points interrupts straight at it.

mod free_list;

use core::alloc::{GlobalAlloc, Layout};

use free_list::FreeList;

use crate::layout;
use crate::memory::table::{Caching, Flags};
use crate::memory::{self, Page};
use crate::sync::IrqSpinLock;

/// The `GlobalAlloc` shim. All it does is hold the lock; the policy is in the
/// allocator behind it.
pub struct Heap(IrqSpinLock<FreeList>);

#[global_allocator]
static KERNEL_HEAP: Heap = Heap(IrqSpinLock::new(FreeList::new()));

unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.0.lock().alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { self.0.lock().dealloc(ptr, layout) };
    }
}

/// Map the heap and hand it to the allocator.
///
/// # Safety
/// Call once, after `memory::paging::init` -- this maps, so there has to be an
/// address space -- and before anything allocates. An allocation before this
/// finds an empty arena, gets a null pointer back, and dies in the allocation
/// error handler, which is loud and points here.
pub unsafe fn init() {
    let pages = layout::HEAP_SIZE / Page::SIZE as usize;
    unsafe {
        memory::map_pages(
            Page::containing(layout::HEAP_BASE),
            pages,
            Flags::WRITABLE,
            Caching::WriteBack,
        )
    }
    .expect("could not map the kernel heap");

    unsafe {
        KERNEL_HEAP
            .0
            .lock()
            .init(layout::HEAP_BASE.as_u64() as usize, layout::HEAP_SIZE)
    };
}

/// `(bytes in use, total bytes, outstanding allocations)`, for the boot report.
pub fn stats() -> (usize, usize, usize) {
    let heap = KERNEL_HEAP.0.lock();
    (heap.used(), heap.size(), heap.allocations())
}
