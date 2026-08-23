//! Page-table entries, and the four-level table they live in.
//!
//! The bootloader has its own copy of these constants in `boot/src/paging.rs`.
//! That duplication is deliberate -- the two binaries do not link against each
//! other, and the bootloader's copy dies the moment the kernel takes over -- but
//! this version differs in one deliberate way: [`Flags`] is *positive*. There is
//! an `EXECUTABLE` bit rather than a `NO_EXECUTE` one, so a forgotten flag gives
//! a read-only, non-executable, supervisor page. Inheriting the hardware's
//! polarity would mean a forgotten flag gives an executable one, and W^X is
//! exactly the invariant that should not depend on remembering.
//!
//! Everything about the hardware encoding therefore stays inside [`Entry`].

use core::cell::UnsafeCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

use super::addr::{Frame, PhysAddr};

/// The two page sizes this kernel maps. 1 GiB pages exist; nothing here has a
/// use for one, and pretending otherwise would be untested code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PageSize {
    Size4KiB,
    Size2MiB,
    /// Never built by this kernel or its bootloader. It exists so `translate`
    /// can describe one honestly if firmware left one behind, rather than
    /// reporting "not mapped" for an address that plainly is.
    Size1GiB,
}

impl PageSize {
    pub const fn bytes(self) -> u64 {
        match self {
            Self::Size4KiB => 4096,
            Self::Size2MiB => 2 * 1024 * 1024,
            Self::Size1GiB => 1024 * 1024 * 1024,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Size4KiB => "4 KiB",
            Self::Size2MiB => "2 MiB",
            Self::Size1GiB => "1 GiB",
        }
    }
}

/// Which table an entry was read out of.
///
/// Carried around because bit 7 means two different things depending on it, and
/// there is no way to tell from the entry alone. See [`Entry::is_huge`].
///
/// There is deliberately no `Pt` variant. In a page table bit 7 is `PAT`, so
/// "is this entry huge?" is not a question with an answer there -- a page-table
/// entry is always a leaf. Leaving the variant out makes the question unaskable
/// rather than answerable-and-wrong, which matters because a write-combining
/// 4 KiB page has bit 7 set and anything that asked would be told yes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Pml4,
    Pdpt,
    Pd,
}

/// The memory type a mapping asks the cache for.
///
/// Kept separate from [`Flags`] because it is not a bitfield: the three bits
/// that encode it (`PWT`, `PCD`, `PAT`) form an index into the `IA32_PAT` MSR,
/// and one of them moves depending on the page size.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Caching {
    /// PAT slot 0. Normal RAM.
    WriteBack,
    /// PAT slot 1.
    WriteThrough,
    /// PAT slot 3: strong uncacheable. What MMIO gets.
    ///
    /// Distinct from slot 2's `UC-`, which looks identical from Rust and is
    /// not: `UC-` is the weaker kind that an MTRR is allowed to override into
    /// write-combining. Device registers need the kind nothing can override --
    /// the SDM requires it for the local APIC page specifically -- so this
    /// selects slot 3 by setting `PWT` as well as `PCD`.
    Uncached,
    /// PAT slot 4, which `memory::paging` reprograms from write-back.
    ///
    /// The only PAT type that can override an MTRR `UC` region -- everything
    /// else collapses back to `UC` there, which is why `PWT`/`PCD` alone cannot
    /// make the framebuffer fast.
    WriteCombining,
}

/// Whether this CPU implements NX and PAT.
///
/// Both default to *off* and are set once by `memory::paging::init`. Failing
/// closed matters here: setting bit 63 with `EFER.NXE` clear does not make a
/// page non-executable, it makes bit 63 a **reserved** bit, and then every
/// access faults -- including the page-fault handler's own instruction fetch,
/// which is a triple fault and no output at all. The bootloader enables `NXE`
/// only when CPUID says NX exists, so the kernel re-derives both rather than
/// inheriting a decision it cannot see.
static NX_AVAILABLE: AtomicBool = AtomicBool::new(false);
static PAT_AVAILABLE: AtomicBool = AtomicBool::new(false);

/// # Safety
/// Call once, before any [`Entry`] is built, with values that came from CPUID
/// and with `EFER.NXE` already set if `nx` is true.
pub unsafe fn set_features(nx: bool, pat: bool) {
    NX_AVAILABLE.store(nx, Ordering::Relaxed);
    PAT_AVAILABLE.store(pat, Ordering::Relaxed);
}

pub fn nx_available() -> bool {
    NX_AVAILABLE.load(Ordering::Relaxed)
}

pub fn pat_available() -> bool {
    PAT_AVAILABLE.load(Ordering::Relaxed)
}

/// What a mapping is allowed to do. Positive polarity; see the module docs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Flags(u8);

impl Flags {
    /// Present, read-only, non-executable, supervisor. The safe default.
    pub const NONE: Self = Self(0);
    pub const WRITABLE: Self = Self(1 << 0);
    pub const EXECUTABLE: Self = Self(1 << 1);
    pub const USER: Self = Self(1 << 2);
    /// Survives a `cr3` reload. Nothing sets this yet, and nothing should until
    /// `CR4.PGE` is enabled -- see the note in `memory::paging`.
    pub const GLOBAL: Self = Self(1 << 3);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl core::ops::BitOr for Flags {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl fmt::Debug for Flags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Fixed-width, so a column of these lines up: r/w, -/x, -/u, -/g.
        f.write_str(if self.contains(Self::WRITABLE) {
            "rw"
        } else {
            "r-"
        })?;
        f.write_str(if self.contains(Self::EXECUTABLE) {
            "x"
        } else {
            "-"
        })?;
        f.write_str(if self.contains(Self::USER) { "u" } else { "-" })?;
        f.write_str(if self.contains(Self::GLOBAL) {
            "g"
        } else {
            "-"
        })
    }
}

/// The physical-address bits of an entry: 51:12.
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

const BIT_PRESENT: u64 = 1 << 0;
const BIT_WRITABLE: u64 = 1 << 1;
const BIT_USER: u64 = 1 << 2;
const BIT_WRITE_THROUGH: u64 = 1 << 3;
const BIT_NO_CACHE: u64 = 1 << 4;
/// Bit 7. `PS` in a PDPTE or PDE, `PAT` in a PTE. That collision is the whole
/// reason [`Entry::is_huge`] takes a [`Level`] and [`Entry::caching`] takes a
/// [`PageSize`].
const BIT_HUGE: u64 = 1 << 7;
const BIT_GLOBAL: u64 = 1 << 8;
const BIT_NO_EXECUTE: u64 = 1 << 63;

/// Where the `PAT` bit sits for a given page size.
const fn pat_bit(size: PageSize) -> u64 {
    match size {
        PageSize::Size4KiB => 1 << 7,
        PageSize::Size2MiB | PageSize::Size1GiB => 1 << 12,
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Entry(u64);

impl Entry {
    pub const EMPTY: Self = Self(0);

    pub const fn is_present(self) -> bool {
        self.0 & BIT_PRESENT != 0
    }

    /// Is this entry a leaf rather than a pointer to the next table?
    ///
    /// Takes the level because bit 7 is `PS` in a page directory and `PAT` in a
    /// page table, and [`Level`] has no `Pt` variant so the ambiguous case
    /// cannot be reached at all.
    pub const fn is_huge(self, level: Level) -> bool {
        match level {
            Level::Pdpt | Level::Pd => self.0 & BIT_HUGE != 0,
            // A PML4 entry is always a pointer; bit 7 is ignored there.
            Level::Pml4 => false,
        }
    }

    pub const fn addr(self) -> PhysAddr {
        PhysAddr::new(self.0 & ADDR_MASK)
    }

    /// The frame this entry points at. For a 2 MiB leaf, the first of the 512
    /// it covers.
    pub const fn frame(self) -> Frame {
        Frame::containing(self.addr())
    }

    pub fn flags(self, size: PageSize) -> Flags {
        let _ = size;
        let mut flags = Flags::NONE;
        if self.0 & BIT_WRITABLE != 0 {
            flags = flags.union(Flags::WRITABLE);
        }
        // No NX bit set means executable -- which is also what a CPU without NX
        // gives you, honestly reported rather than wished away.
        if self.0 & BIT_NO_EXECUTE == 0 {
            flags = flags.union(Flags::EXECUTABLE);
        }
        if self.0 & BIT_USER != 0 {
            flags = flags.union(Flags::USER);
        }
        if self.0 & BIT_GLOBAL != 0 {
            flags = flags.union(Flags::GLOBAL);
        }
        flags
    }

    /// The PAT index this entry selects, decoded against the slot assignment
    /// `memory::paging::init` programs.
    pub fn caching(self, size: PageSize) -> Caching {
        let index = ((self.0 & pat_bit(size) != 0) as u8) << 2
            | ((self.0 & BIT_NO_CACHE != 0) as u8) << 1
            | (self.0 & BIT_WRITE_THROUGH != 0) as u8;
        match index {
            0 => Caching::WriteBack,
            1 => Caching::WriteThrough,
            4 => Caching::WriteCombining,
            // 2 is `UC-` and 3 is `UC`. Nothing here asks for the difference on
            // the way back out, and both are uncacheable.
            _ => Caching::Uncached,
        }
    }

    /// Build a leaf entry.
    ///
    /// Degrades rather than faults on a CPU that lacks the feature: no NX means
    /// the bit is dropped, no PAT means write-combining becomes uncached. Both
    /// give a slower or more permissive mapping; setting the bit anyway gives a
    /// reserved-bit fault on every access.
    pub fn leaf(frame: Frame, flags: Flags, caching: Caching, size: PageSize) -> Self {
        let mut bits = (frame.start().as_u64() & ADDR_MASK) | BIT_PRESENT;
        if flags.contains(Flags::WRITABLE) {
            bits |= BIT_WRITABLE;
        }
        if flags.contains(Flags::USER) {
            bits |= BIT_USER;
        }
        if flags.contains(Flags::GLOBAL) {
            bits |= BIT_GLOBAL;
        }
        if !flags.contains(Flags::EXECUTABLE) && nx_available() {
            bits |= BIT_NO_EXECUTE;
        }
        if !matches!(size, PageSize::Size4KiB) {
            bits |= BIT_HUGE;
        }
        bits |= match caching {
            Caching::WriteBack => 0,
            Caching::WriteThrough => BIT_WRITE_THROUGH,
            // Both bits: PCD alone is index 2, which is `UC-`.
            Caching::Uncached => BIT_NO_CACHE | BIT_WRITE_THROUGH,
            Caching::WriteCombining if pat_available() => pat_bit(size),
            Caching::WriteCombining => BIT_NO_CACHE | BIT_WRITE_THROUGH,
        };
        Self(bits)
    }

    /// Build a pointer to the next table down.
    ///
    /// Always `PRESENT | WRITABLE` and never NX, whatever the leaf beneath will
    /// be. The CPU takes the most restrictive write bit and the *union* of NX
    /// across the whole walk, so a restrictive intermediate would clamp every
    /// leaf under it -- including leaves mapped later by unrelated code.
    /// Permissions belong on the leaf.
    ///
    /// `USER` is the exception, and `user` is why this takes an argument at
    /// all: that bit is an AND across the walk rather than an OR, so a leaf is
    /// reachable from ring 3 only if *every* entry above it has it. It cannot be
    /// left to the leaf, and it cannot be set unconditionally either -- an
    /// always-`USER` intermediate over a kernel page is how ring 3 reads kernel
    /// memory, silently, with nothing faulting to say so.
    pub fn table(frame: Frame, user: bool) -> Self {
        let bits = (frame.start().as_u64() & ADDR_MASK) | BIT_PRESENT | BIT_WRITABLE;
        Self(if user { bits | BIT_USER } else { bits })
    }

    /// Whether ring 3 may pass through or read this entry.
    ///
    /// Separate from [`flags`](Self::flags) because that one needs a
    /// [`PageSize`] to place the PAT bit, and an intermediate entry has no size
    /// to give it. `USER` is bit 2 at every level.
    pub const fn is_user(self) -> bool {
        self.0 & BIT_USER != 0
    }
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#018x} raw {:#x}", self.addr().as_u64(), self.0)
    }
}

pub const ENTRIES: usize = 512;

/// One 4 KiB table, at any of the four levels.
///
/// The entries sit behind an `UnsafeCell` and every access is volatile, for the
/// same reason `sync::Global` exists: this is memory the *hardware* reads on
/// every walk, concurrently and without asking. Handing out `&mut` to it would
/// be claiming an exclusivity that does not exist -- the page walker is another
/// writer, for the accessed and dirty bits alone. So [`at`](Self::at) yields a
/// shared reference and mutation goes through it.
#[repr(C, align(4096))]
pub struct PageTable {
    entries: UnsafeCell<[Entry; ENTRIES]>,
}

const _: () = assert!(size_of::<PageTable>() == 4096);
const _: () = assert!(align_of::<PageTable>() == 4096);

impl PageTable {
    /// Reach a table through the direct map.
    ///
    /// This is the trick that makes a mapper possible without a recursive
    /// mapping or a temporary window: every physical frame is already visible at
    /// a fixed offset, so a page table is a pointer cast away. It is also why
    /// phase 2's direct map had to exist before any of this could.
    ///
    /// # Safety
    /// `frame` must hold a page table and the direct map must cover it. Both
    /// hold for anything reached by walking down from `cr3`.
    pub unsafe fn at<'a>(frame: Frame) -> &'a Self {
        unsafe { &*frame.start().as_mut_ptr::<Self>() }
    }

    pub fn get(&self, index: usize) -> Entry {
        unsafe { core::ptr::read_volatile(self.entries.get().cast::<Entry>().add(index)) }
    }

    /// Does this table have no present entries left?
    ///
    /// Scanned rather than counted. A use count per table would be O(1) here
    /// and would also be one more invariant to keep true across every path that
    /// touches an entry -- and a use count that drifts low is a page table
    /// freed while something still points at it. Unmapping is rare enough that
    /// 512 reads cost nothing worth having.
    pub fn is_empty(&self) -> bool {
        (0..ENTRIES).all(|index| !self.get(index).is_present())
    }

    /// Install an entry.
    ///
    /// A page-table entry is eight naturally-aligned bytes, so this is a single
    /// store and the CPU never sees a half-written one. That is what makes
    /// swapping a 2 MiB leaf for a table pointer safe to do to the live address
    /// space -- there is no instant at which the range is unmapped.
    pub fn set(&self, index: usize, entry: Entry) {
        unsafe { core::ptr::write_volatile(self.entries.get().cast::<Entry>().add(index), entry) };
    }
}
