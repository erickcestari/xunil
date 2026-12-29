//! A bitmap of physical frames.
//!
//! One bit per 4 KiB frame, `1` meaning in use. The convention matters: the
//! bitmap is created full of ones, so every frame starts reserved and bits are
//! cleared only for memory the bootloader's map positively describes as usable.
//! A region nobody accounted for, or a `MemoryKind` added later and not handled
//! here, therefore stays un-allocatable. Failing closed turns an oversight into
//! wasted memory instead of into corruption.

use xnuil_boot_info::{MemoryKind, MemoryRegion};

use super::addr::{Frame, PhysAddr};

/// Nothing below this is ever handed out.
///
/// Real-mode interrupt vectors, the BIOS data area and assorted firmware
/// scratch live down here, and bringing up secondary CPUs later needs a
/// trampoline page below 1 MiB because they start in real mode. Reserving it
/// also makes frame 0 permanently invalid, so a physical address of zero is
/// unambiguously "nothing" rather than "the first frame".
const LOW_MEMORY_LIMIT: u64 = 1024 * 1024;

const BITS_PER_WORD: usize = u64::BITS as usize;

fn is_usable(region: &&MemoryRegion) -> bool {
    region.kind == MemoryKind::Usable
}

/// Whether the memory is free now, or comes back later through
/// [`BitmapAllocator::reclaim`].
fn becomes_free(region: &&MemoryRegion) -> bool {
    match region.kind {
        MemoryKind::Usable
        | MemoryKind::Bootloader
        | MemoryKind::PageTables
        | MemoryKind::BootInfo => true,
        MemoryKind::KernelAndStack
        | MemoryKind::Framebuffer
        | MemoryKind::AcpiReclaimable
        | MemoryKind::AcpiNvs
        | MemoryKind::UefiRuntime
        | MemoryKind::Reserved
        | MemoryKind::BadMemory
        | MemoryKind::Initrd => false,
    }
}

pub struct BitmapAllocator {
    bitmap: &'static mut [u64],
    /// Frames the bitmap describes, counting from physical zero.
    frames: usize,
    free: usize,
    /// Where the next scan starts. Not a guarantee, just a way to avoid
    /// rescanning the low frames on every allocation.
    hint: usize,
    bitmap_start: Frame,
    bitmap_frames: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub total: usize,
    pub free: usize,
    pub used: usize,
}

impl Stats {
    pub const fn total_bytes(&self) -> u64 {
        self.total as u64 * Frame::SIZE
    }

    pub const fn free_bytes(&self) -> u64 {
        self.free as u64 * Frame::SIZE
    }
}

impl BitmapAllocator {
    /// Carve a bitmap out of the memory map and populate it.
    ///
    /// # Safety
    /// `regions` must be the live map from the bootloader, and the direct map
    /// must cover every usable region it describes.
    pub unsafe fn new(regions: &[MemoryRegion]) -> Option<Self> {
        // Cover physical memory as far as the highest byte that is ever free,
        // because `reclaim` cannot give back a frame the bitmap has no bit for.
        // Sizing to the whole mapped address space would spend 128 KiB
        // describing MMIO that will never be a frame.
        let highest = regions.iter().filter(becomes_free).map(|r| r.end).max()?;
        let frames = (highest / Frame::SIZE) as usize;
        let bytes = (frames.div_ceil(8) as u64).next_multiple_of(Frame::SIZE);

        // The largest usable region, not the first: it is the one that fits if
        // anything does.
        let host = regions
            .iter()
            .filter(is_usable)
            .filter_map(|region| {
                let start = PhysAddr::new(region.start).align_up(Frame::SIZE);
                let available = region.end.saturating_sub(start.as_u64());
                (available >= bytes).then_some((start, available))
            })
            .max_by_key(|(_, available)| *available)?;
        let bitmap_start = Frame::containing(host.0);

        let bitmap = unsafe {
            core::slice::from_raw_parts_mut(
                bitmap_start.start().as_mut_ptr::<u64>(),
                (bytes / 8) as usize,
            )
        };
        // Everything reserved, including the bits past `frames` at the tail.
        bitmap.fill(u64::MAX);

        let mut allocator = Self {
            bitmap,
            frames,
            free: 0,
            hint: 0,
            bitmap_start,
            bitmap_frames: (bytes / Frame::SIZE) as usize,
        };

        allocator.release_all(regions, MemoryKind::Usable);
        allocator.reserve_permanent();

        Some(allocator)
    }

    /// Hand every frame of every `kind` region to the allocator.
    ///
    /// Rounds inward: a frame that is only partly covered is not covered.
    fn release_all(&mut self, regions: &[MemoryRegion], kind: MemoryKind) {
        for region in regions.iter().filter(|region| region.kind == kind) {
            let first = PhysAddr::new(region.start).align_up(Frame::SIZE);
            let last = PhysAddr::new(region.end).align_down(Frame::SIZE);
            self.release(first, last);
        }
    }

    /// Take back the ranges that are never allocatable no matter what a region
    /// list says.
    ///
    /// Always runs *after* a release, because both of these overlap memory a
    /// release will have just handed out: low memory sits inside a usable
    /// region, and a `Bootloader` region can dip below 1 MiB too.
    fn reserve_permanent(&mut self) {
        self.reserve(PhysAddr::ZERO, PhysAddr::new(LOW_MEMORY_LIMIT));
        let bitmap_end =
            self.bitmap_start.start().as_u64() + self.bitmap_frames as u64 * Frame::SIZE;
        self.reserve(self.bitmap_start.start(), PhysAddr::new(bitmap_end));
    }

    /// Give the allocator memory that was in use during boot and is not any
    /// more. Returns the frames actually recovered.
    ///
    /// `kind` must be one that [`becomes_free`] knows about, or its frames may
    /// be past the end of the bitmap and never come back.
    pub fn reclaim(&mut self, regions: &[MemoryRegion], kind: MemoryKind) -> usize {
        let before = self.free;
        self.release_all(regions, kind);
        self.reserve_permanent();
        // Measured across the whole operation, so anything `reserve_permanent`
        // takes straight back is not counted as recovered.
        self.free - before
    }

    fn word_and_bit(index: usize) -> (usize, u64) {
        (index / BITS_PER_WORD, 1 << (index % BITS_PER_WORD))
    }

    fn is_used(&self, index: usize) -> bool {
        let (word, bit) = Self::word_and_bit(index);
        self.bitmap[word] & bit != 0
    }

    /// Mark one frame used. Returns whether this changed anything, which is how
    /// `free` stays accurate across overlapping reservations.
    fn mark_used(&mut self, index: usize) -> bool {
        let (word, bit) = Self::word_and_bit(index);
        let changed = self.bitmap[word] & bit == 0;
        self.bitmap[word] |= bit;
        if changed {
            self.free -= 1;
        }
        changed
    }

    fn mark_free(&mut self, index: usize) -> bool {
        let (word, bit) = Self::word_and_bit(index);
        let changed = self.bitmap[word] & bit != 0;
        self.bitmap[word] &= !bit;
        if changed {
            self.free += 1;
        }
        changed
    }

    fn frame_range(&self, start: PhysAddr, end: PhysAddr) -> core::ops::Range<usize> {
        let first = Frame::containing(start).index().min(self.frames);
        let last = Frame::containing(end).index().min(self.frames);
        first..last
    }

    fn release(&mut self, start: PhysAddr, end: PhysAddr) {
        for index in self.frame_range(start, end) {
            self.mark_free(index);
        }
    }

    fn reserve(&mut self, start: PhysAddr, end: PhysAddr) {
        for index in self.frame_range(start, end) {
            self.mark_used(index);
        }
    }

    /// Index of the lowest free frame, starting from the hint and wrapping.
    ///
    /// Scanning whole words at a time and skipping the all-ones ones is what
    /// keeps this cheap on a mostly-full bitmap.
    fn find_free(&self) -> Option<usize> {
        let words = self.frames.div_ceil(BITS_PER_WORD);
        let start = (self.hint / BITS_PER_WORD).min(words);
        for word in (start..words).chain(0..start) {
            let value = self.bitmap[word];
            if value == u64::MAX {
                continue;
            }
            // The lowest zero bit is the count of set bits below it.
            let index = word * BITS_PER_WORD + value.trailing_ones() as usize;
            if index < self.frames {
                return Some(index);
            }
        }
        None
    }

    /// Take a frame, zeroed.
    ///
    /// Zeroing is the allocator's job rather than the caller's because both of
    /// the callers coming next depend on it: a page table with a stale entry is
    /// a wild mapping, and a userspace page with stale contents is a kernel
    /// information leak. One place to get it right beats every caller
    /// remembering.
    pub fn alloc(&mut self) -> Option<Frame> {
        let index = self.find_free()?;
        self.mark_used(index);
        self.hint = index + 1;

        let frame = Frame::from_index(index);
        unsafe {
            core::ptr::write_bytes(frame.start().as_mut_ptr::<u8>(), 0, Frame::SIZE as usize);
        }
        Some(frame)
    }

    /// Give a frame back.
    ///
    /// Both failures here are programmer errors rather than runtime conditions,
    /// so they panic: with the phase 1 handler that is a backtrace pointing at
    /// the culprit, which beats a corrupted bitmap discovered hours later.
    pub fn free(&mut self, frame: Frame) {
        let index = frame.index();
        assert!(
            index < self.frames,
            "free of {frame:?}, which is outside the {} frames the bitmap covers",
            self.frames,
        );
        assert!(self.is_used(index), "double free of {frame:?}");
        self.mark_free(index);
        self.hint = self.hint.min(index);
    }

    pub fn is_free(&self, frame: Frame) -> bool {
        let index = frame.index();
        index < self.frames && !self.is_used(index)
    }

    pub fn stats(&self) -> Stats {
        Stats {
            total: self.frames,
            free: self.free,
            used: self.frames - self.free,
        }
    }

    /// Where the bitmap put itself, as `(start, byte length)`.
    pub fn bitmap_location(&self) -> (Frame, u64) {
        (self.bitmap_start, self.bitmap_frames as u64 * Frame::SIZE)
    }
}
