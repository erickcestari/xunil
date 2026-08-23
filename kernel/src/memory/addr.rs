//! Typed physical addresses.
//!
//! Physical and virtual addresses are both `u64` to the hardware, and until now
//! they were both `u64` to the compiler too. That is the bug class that kills
//! kernels quietly: phase 3 unmaps the identity map, and every physical address
//! that was being dereferenced directly turns into a fault, or worse into a
//! valid-looking access to something else entirely.
//!
//! A `PhysAddr` cannot be dereferenced. Getting a pointer out of one costs an
//! `unsafe` block and names the direct map, which is exactly the reminder that
//! the assumption is "this is mapped somewhere".

use core::fmt;

use xnuil_boot_info::PHYSICAL_MEMORY_OFFSET;

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PhysAddr(u64);

impl PhysAddr {
    pub const ZERO: Self = Self(0);

    pub const fn new(address: u64) -> Self {
        Self(address)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }

    pub const fn align_down(self, align: u64) -> Self {
        Self(self.0 & !(align - 1))
    }

    pub const fn align_up(self, align: u64) -> Self {
        Self((self.0 + align - 1) & !(align - 1))
    }

    /// The direct-map pointer for this physical address.
    ///
    /// # Safety
    /// Sound only while the direct map covers `self` — everything below the
    /// 4 GiB the bootloader mapped — and only for a `T` that is actually there.
    pub const unsafe fn as_mut_ptr<T>(self) -> *mut T {
        (self.0 + PHYSICAL_MEMORY_OFFSET) as *mut T
    }
}

impl fmt::Debug for PhysAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PhysAddr({:#018x})", self.0)
    }
}

/// A 4 KiB physical frame, identified by its start address.
///
/// The alignment invariant lives in the constructors: a `Frame` that exists is
/// a `Frame` that is aligned, so nothing downstream has to re-check.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Frame(PhysAddr);

impl Frame {
    pub const SIZE: u64 = 4096;

    /// The frame this address falls inside, rounding down.
    pub const fn containing(address: PhysAddr) -> Self {
        Self(address.align_down(Self::SIZE))
    }

    pub const fn from_index(index: usize) -> Self {
        Self(PhysAddr::new(index as u64 * Self::SIZE))
    }

    pub const fn index(self) -> usize {
        (self.0.as_u64() / Self::SIZE) as usize
    }

    pub const fn start(self) -> PhysAddr {
        self.0
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Frame({:#018x})", self.0.as_u64())
    }
}

/// A virtual address.
///
/// The counterpart to [`PhysAddr`], and the reason both exist: the two are the
/// same `u64` to the hardware, and every mapping bug starts with one being used
/// where the other was meant.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct VirtAddr(u64);

impl VirtAddr {
    pub const fn new(address: u64) -> Self {
        Self(address)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }

    pub const fn align_down(self, align: u64) -> Self {
        Self(self.0 & !(align - 1))
    }

    pub const fn align_up(self, align: u64) -> Self {
        Self((self.0 + align - 1) & !(align - 1))
    }

    /// Where `phys` appears in the direct map.
    pub const fn from_phys(phys: PhysAddr) -> Self {
        Self(phys.as_u64() + PHYSICAL_MEMORY_OFFSET)
    }

    /// Bits 63:48 must all equal bit 47. The CPU rejects anything else before it
    /// reaches the page tables, and it is a `#GP` rather than a `#PF` -- which
    /// is why a mapper has to check for it rather than letting the walk fail.
    pub const fn is_canonical(self) -> bool {
        let sign_extended = ((self.0 as i64) << 16) >> 16;
        sign_extended as u64 == self.0
    }

    pub const fn pml4_index(self) -> usize {
        ((self.0 >> 39) & 0x1ff) as usize
    }

    pub const fn pdpt_index(self) -> usize {
        ((self.0 >> 30) & 0x1ff) as usize
    }

    pub const fn pd_index(self) -> usize {
        ((self.0 >> 21) & 0x1ff) as usize
    }

    pub const fn pt_index(self) -> usize {
        ((self.0 >> 12) & 0x1ff) as usize
    }
}

impl fmt::Debug for VirtAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VirtAddr({:#018x})", self.0)
    }
}

/// A 4 KiB virtual page, identified by its start address.
///
/// Same discipline as [`Frame`]: the alignment invariant lives in the
/// constructors, so a `Page` that exists is a `Page` that is aligned.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Page(VirtAddr);

impl Page {
    pub const SIZE: u64 = 4096;
    /// A 2 MiB page: 512 of the above, and one page-directory entry.
    pub const LARGE_SIZE: u64 = 512 * Self::SIZE;

    pub const fn containing(address: VirtAddr) -> Self {
        Self(address.align_down(Self::SIZE))
    }

    /// The 2 MiB page `address` falls inside.
    pub const fn containing_large(address: VirtAddr) -> Self {
        Self(address.align_down(Self::LARGE_SIZE))
    }

    pub const fn start(self) -> VirtAddr {
        self.0
    }

    /// The page `count` pages further up.
    pub const fn offset(self, count: u64) -> Self {
        Self(VirtAddr::new(self.0.as_u64() + count * Self::SIZE))
    }
}

impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Page({:#018x})", self.0.as_u64())
    }
}
