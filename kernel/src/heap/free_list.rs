//! A free list, so memory handed back can be handed out again.
//!
//! The blocks are the bookkeeping: each free region holds its own size and a
//! pointer to the next one, written into the free memory itself, so the list
//! costs nothing while the heap is full and needs no side table. That is also
//! why there is a minimum block size -- a region too small to hold a [`Node`]
//! has nowhere to record that it is free, so it cannot be tracked at all.
//!
//! The list is kept **sorted by address**, which is not for search speed. It is
//! so that `dealloc` can see whether the blocks either side of the one coming
//! back are also free and merge with them. Without that, freeing three adjacent
//! allocations leaves three separate holes, and an allocation the size of all
//! three fails with the memory sitting right there, unusable. Coalescing is the
//! difference between a free list and a slow leak.

use core::alloc::Layout;
use core::mem::{align_of, size_of};
use core::ptr;

/// The header written into a free block. Its size and alignment are the floor
/// for every allocation, because every allocation must be able to become one of
/// these when it is freed.
struct Node {
    size: usize,
    next: Option<&'static mut Node>,
}

impl Node {
    const fn new(size: usize) -> Self {
        Self { size, next: None }
    }

    fn start(&self) -> usize {
        self as *const Self as usize
    }

    fn end(&self) -> usize {
        self.start() + self.size
    }
}

pub struct FreeList {
    /// A dummy node whose `next` is the real head. Having one removes the
    /// special case for "insert before the first block" from every path below.
    head: Node,
    start: usize,
    end: usize,
    allocations: usize,
}

impl FreeList {
    pub const fn new() -> Self {
        Self {
            head: Node::new(0),
            start: 0,
            end: 0,
            allocations: 0,
        }
    }

    /// # Safety
    /// `start .. start + size` must be mapped, writable, and owned entirely by
    /// this allocator for the rest of the kernel's life.
    pub unsafe fn init(&mut self, start: usize, size: usize) {
        self.start = start;
        self.end = start + size;
        self.allocations = 0;
        unsafe { self.release(start, size) };
    }

    pub const fn size(&self) -> usize {
        self.end - self.start
    }

    pub const fn allocations(&self) -> usize {
        self.allocations
    }

    /// Bytes not currently on the free list.
    pub fn used(&self) -> usize {
        let mut free = 0;
        let mut cursor = &self.head;
        while let Some(node) = cursor.next.as_ref() {
            free += node.size;
            cursor = node;
        }
        self.size() - free
    }

    /// Put `[start, start + size)` on the list, merged with whatever it touches.
    ///
    /// # Safety
    /// The range must be inside the arena and not currently allocated or free.
    unsafe fn release(&mut self, start: usize, size: usize) {
        assert!(size >= size_of::<Node>(), "block too small to track");
        assert_eq!(start % align_of::<Node>(), 0, "block misaligned for a node");

        // Walk to the last block that starts below this one; the list is sorted,
        // so that is the only place this can go.
        let mut cursor = &mut self.head;
        while cursor.next.is_some() && cursor.next.as_ref().unwrap().start() < start {
            cursor = cursor.next.as_mut().unwrap();
        }

        // Merge forward: if the block after us begins exactly where we end,
        // swallow it rather than linking to it.
        let mut size = size;
        if let Some(after) = cursor.next.as_ref()
            && start + size == after.start()
        {
            size += after.size;
            cursor.next = cursor.next.take().unwrap().next.take();
        }

        // Merge backward: if we begin exactly where the block before us ends,
        // it just gets longer and no new node is written at all. `cursor` is
        // the dummy head when there is nothing before us, and its `end()` is
        // meaningless -- but it is also never equal to a real address, because
        // the head lives in `.bss` and the arena does not.
        if cursor.size != 0 && cursor.end() == start {
            cursor.size += size;
            return;
        }

        let node = start as *mut Node;
        unsafe {
            let mut fresh = Node::new(size);
            fresh.next = cursor.next.take();
            node.write(fresh);
            cursor.next = Some(&mut *node);
        }
    }

    pub fn alloc(&mut self, layout: Layout) -> *mut u8 {
        let (size, align) = Self::size_align(layout);

        let mut cursor = &mut self.head;
        loop {
            let Some(candidate) = cursor.next.as_ref() else {
                return ptr::null_mut();
            };
            let Some((start, end)) = Self::carve(candidate, size, align) else {
                cursor = cursor.next.as_mut().unwrap();
                continue;
            };

            let block = cursor.next.take().unwrap();
            let (block_start, block_end) = (block.start(), block.end());
            cursor.next = block.next.take();

            // Whatever the alignment skipped at the front, and whatever is left
            // at the back, go back on the list as blocks of their own. `carve`
            // has already established both are either empty or big enough.
            if start > block_start {
                unsafe { self.release(block_start, start - block_start) };
            }
            if block_end > end {
                unsafe { self.release(end, block_end - end) };
            }

            self.allocations += 1;
            return start as *mut u8;
        }
    }

    /// # Safety
    /// `ptr` must have come from [`alloc`](Self::alloc) with this same `layout`.
    pub unsafe fn dealloc(&mut self, ptr: *mut u8, layout: Layout) {
        let (size, _) = Self::size_align(layout);
        self.allocations -= 1;
        unsafe { self.release(ptr as usize, size) };
    }

    /// Where an allocation of `size`/`align` would sit inside `block`, if it
    /// fits at all.
    ///
    /// The subtle half is the leftovers. Alignment can leave a gap at the front
    /// and the request can leave a tail at the back, and each has to be either
    /// nothing at all or big enough to hold a [`Node`] -- a four-byte gap
    /// cannot be recorded as free, and pretending otherwise silently loses it
    /// or, worse, writes a node header over the next block.
    ///
    /// A front gap that is too small is *moved*, not refused. Blocks are only
    /// guaranteed 8-aligned, because that is all `release` demands and all
    /// `size_align` produces -- so a block starting 8 past a 16-byte boundary
    /// meets any 16-aligned request with an 8-byte gap, which cannot be
    /// recorded. Refusing there rejects an allocation the block plainly has
    /// room for, and with one free block left that is a null pointer against a
    /// nearly empty heap. Skipping one more alignment step costs `align` bytes
    /// and makes the gap recordable, because a gap smaller than
    /// `size_of::<Node>()` implies an `align` at least that large.
    fn carve(block: &Node, size: usize, align: usize) -> Option<(usize, usize)> {
        let mut start = align_up(block.start(), align)?;
        if start != block.start() && start - block.start() < size_of::<Node>() {
            start = start.checked_add(align)?;
        }

        let end = start.checked_add(size)?;
        if end > block.end() {
            return None;
        }

        let front = start - block.start();
        debug_assert!(front == 0 || front >= size_of::<Node>());
        let back = block.end() - end;
        if back != 0 && back < size_of::<Node>() {
            return None;
        }
        Some((start, end))
    }

    /// Round a request up so that the block it occupies can become a [`Node`]
    /// the moment it is freed.
    ///
    /// Both halves matter. Too small and `dealloc` has nowhere to write the
    /// header; misaligned and the header is written to an address the compiler
    /// is entitled to assume is aligned.
    fn size_align(layout: Layout) -> (usize, usize) {
        let layout = layout
            .align_to(align_of::<Node>())
            .expect("alignment overflow")
            .pad_to_align();
        (layout.size().max(size_of::<Node>()), layout.align())
    }
}

/// Round `value` up to a multiple of `align`, which must be a power of two.
///
/// `None` rather than wrapping: `overflow-checks` is on in release, and a panic
/// raised inside the allocator reaches a panic handler that may want to
/// allocate.
fn align_up(value: usize, align: usize) -> Option<usize> {
    debug_assert!(align.is_power_of_two());
    value.checked_add(align - 1).map(|sum| sum & !(align - 1))
}
