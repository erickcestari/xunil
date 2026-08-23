//! The simplest allocator that works: a pointer that only goes up.
//!
//! Every `alloc` rounds the pointer up to the requested alignment and moves it
//! past the request. `dealloc` cannot do anything useful with a single block,
//! because there is nowhere to write down that it is free -- so it counts
//! outstanding allocations instead, and when the count reaches zero it knows the
//! whole arena is idle and rewinds to the start.
//!
//! That is the honest floor of what an allocator can be. It makes `Vec` and
//! `Box` work; it also means a program that holds one long-lived allocation and
//! churns short-lived ones next to it runs out of memory with the arena almost
//! entirely free. The free list that replaces it exists for exactly that case.

use core::alloc::Layout;
use core::ptr;

pub struct Bump {
    start: usize,
    end: usize,
    /// Where the next allocation starts. Only ever moves up, except for the
    /// rewind below.
    next: usize,
    /// Outstanding allocations, which is the only thing `dealloc` can usefully
    /// record.
    allocations: usize,
}

impl Bump {
    pub const fn new() -> Self {
        Self {
            start: 0,
            end: 0,
            next: 0,
            allocations: 0,
        }
    }

    /// # Safety
    /// `start .. start + size` must be mapped, writable, and owned entirely by
    /// this allocator for the rest of the kernel's life.
    pub unsafe fn init(&mut self, start: usize, size: usize) {
        self.start = start;
        self.end = start + size;
        self.next = start;
        self.allocations = 0;
    }

    pub const fn used(&self) -> usize {
        self.next - self.start
    }

    pub const fn size(&self) -> usize {
        self.end - self.start
    }

    pub const fn allocations(&self) -> usize {
        self.allocations
    }

    pub fn alloc(&mut self, layout: Layout) -> *mut u8 {
        let Some(start) = align_up(self.next, layout.align()) else {
            return ptr::null_mut();
        };
        let Some(end) = start.checked_add(layout.size()) else {
            return ptr::null_mut();
        };
        if end > self.end {
            // Out of memory is a null pointer, not a panic. The caller above us
            // is `alloc::alloc`, which turns it into one.
            return ptr::null_mut();
        }

        self.next = end;
        self.allocations += 1;
        start as *mut u8
    }

    pub fn dealloc(&mut self, _ptr: *mut u8, _layout: Layout) {
        self.allocations -= 1;
        if self.allocations == 0 {
            self.next = self.start;
        }
    }
}

/// Round `value` up to a multiple of `align`, which must be a power of two.
///
/// Returns `None` rather than wrapping. `overflow-checks` is on in release, so
/// wrapping would be a panic inside the allocator -- and a panic inside the
/// allocator is a panic handler that may itself want to allocate.
fn align_up(value: usize, align: usize) -> Option<usize> {
    debug_assert!(align.is_power_of_two());
    value.checked_add(align - 1).map(|sum| sum & !(align - 1))
}
