//! The handoff ABI between the bootloader and the kernel.
//!
//! These types are compiled twice, into two binaries built for two different
//! targets, and both copies must agree byte for byte. That is the entire reason
//! this crate exists instead of the structs being declared in each side.
//!
//! Everything here is `#[repr(C)]` and made of fixed-width integers. In
//! particular there are no `Option`s and no slices: neither has a layout
//! guarantee across compilations, and a silently-changed layout here would show
//! up as garbage memory maps rather than as a compile error.

#![no_std]

/// "XNUILBOO" — checked as the first thing `kmain` does.
pub const BOOT_MAGIC: u64 = 0x584e_5549_4c42_4f4f;

/// Bumped whenever a field in [`BootInfo`] moves, is added, or changes meaning.
/// A stale `BOOTX64.EFI` next to a fresh `kernel.elf` then fails loudly instead
/// of reading the wrong offsets.
///
/// 2: added `kernel_stack_size`, so the kernel can bound its own stack when
///    walking frame pointers for a backtrace.
/// 3: split the handoff buffers out of `Bootloader` into their own kind, so the
///    kernel can reclaim the bootloader without freeing the `BootInfo` it is
///    still reading; added `max_phys`, the span the bootloader actually mapped.
/// 4: added `initrd_ptr` and `initrd_len`, the ring-3 program the bootloader
///    read off the ESP beside the kernel.
/// 5: those two now describe a ustar archive rather than a bare ELF image. The
///    fields did not move, which is exactly why this needs a bump -- a stale
///    bootloader would hand a fresh kernel one program where it expects an
///    archive, and the kernel would find no members and quietly run nothing.
pub const BOOT_VERSION: u32 = 5;

/// Base of the direct map: every physical address `p` is readable at
/// `p + PHYSICAL_MEMORY_OFFSET` once we are on our own page tables.
pub const PHYSICAL_MEMORY_OFFSET: u64 = 0xffff_8000_0000_0000;

/// Virtual base the kernel is linked at. Must match `kernel/linker.ld`.
pub const KERNEL_VIRTUAL_BASE: u64 = 0xffff_ffff_8000_0000;

/// What the bootloader hands the kernel. Passed in `rdi` (SysV argument 0).
///
/// Every address in here is a *virtual* address in the direct map, not a
/// physical one, because the kernel unmaps the identity map in a later phase and
/// a physical pointer would turn into a page fault the moment it does.
#[repr(C)]
#[derive(Debug)]
pub struct BootInfo {
    pub magic: u64,
    pub version: u32,
    pub _reserved: u32,

    /// `*const MemoryRegion`, direct-map address. Not a slice: `&[T]` has no
    /// stable layout across compilations.
    pub regions_ptr: u64,
    pub regions_len: u64,

    /// `framebuffer.address == 0` means the firmware gave us no framebuffer.
    pub framebuffer: FramebufferInfo,

    pub physical_memory_offset: u64,
    pub kernel_phys_base: u64,
    pub kernel_virt_base: u64,
    pub kernel_size: u64,
    /// Top of the stack the kernel is entered on (exclusive, 16-byte aligned).
    pub kernel_stack_top: u64,
    /// Size of that stack. The page below it is an unmapped guard page, so this
    /// is also what bounds a frame-pointer walk.
    pub kernel_stack_size: u64,
    /// Physical address of the ACPI RSDP, or 0 if the firmware exposed none.
    pub rsdp_addr: u64,
    /// Physical address of the UEFI system table, kept for RuntimeServices.
    pub uefi_system_table: u64,
    /// The initramfs, read off the ESP beside the kernel. A direct-map pointer
    /// like everything else here, and zero when there was no such file.
    ///
    /// A ustar archive since phase 9; one bare ELF image before that. The kernel
    /// loads members out of it into processes rather than executing anything in
    /// place, so these are file bytes and not a mapping.
    pub initrd_ptr: u64,
    pub initrd_len: u64,

    /// One past the highest physical address the bootloader mapped, and so the
    /// span the kernel's own direct map has to reproduce.
    ///
    /// Carried rather than re-derived: the rule for what counts -- real memory
    /// of any flavour plus the framebuffer, floored at 4 GiB, with reserved and
    /// MMIO ranges excluded so OVMF's 1 TiB window does not cost 8 MiB of page
    /// tables -- is a policy, and it already lives in the bootloader.
    pub max_phys: u64,
}

impl BootInfo {
    /// The one place the kernel is allowed to trust this struct: validate here,
    /// then treat the contents as sound everywhere downstream.
    pub fn validate(&self) -> Result<(), BootInfoError> {
        if self.magic != BOOT_MAGIC {
            return Err(BootInfoError::BadMagic(self.magic));
        }
        if self.version != BOOT_VERSION {
            return Err(BootInfoError::BadVersion(self.version));
        }
        Ok(())
    }

    /// Address range of the kernel stack as `(lowest, one past highest)`.
    pub const fn kernel_stack_range(&self) -> (u64, u64) {
        (
            self.kernel_stack_top - self.kernel_stack_size,
            self.kernel_stack_top,
        )
    }

    /// # Safety
    /// Only sound after [`BootInfo::validate`] succeeded, and only while the
    /// direct map covering `regions_ptr` is live.
    pub unsafe fn regions(&self) -> &'static [MemoryRegion] {
        unsafe {
            core::slice::from_raw_parts(
                self.regions_ptr as *const MemoryRegion,
                self.regions_len as usize,
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootInfoError {
    BadMagic(u64),
    BadVersion(u32),
}

/// A linear framebuffer, described by explicit channel positions.
///
/// The shift/size pairs are not decoration: OVMF reports BGR, and hardcoding
/// `0xRRGGBB` gets you a blue banner and a long afternoon.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FramebufferInfo {
    /// Direct-map address of pixel (0, 0). Zero means "no framebuffer".
    pub address: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    /// Pixels per scanline, which is >= width when the firmware pads rows.
    pub stride: u32,
    pub bpp: u32,
    pub red_shift: u8,
    pub red_size: u8,
    pub green_shift: u8,
    pub green_size: u8,
    pub blue_shift: u8,
    pub blue_size: u8,
    pub _reserved: [u8; 2],
}

impl FramebufferInfo {
    pub const NONE: Self = Self {
        address: 0,
        size: 0,
        width: 0,
        height: 0,
        stride: 0,
        bpp: 0,
        red_shift: 0,
        red_size: 0,
        green_shift: 0,
        green_size: 0,
        blue_shift: 0,
        blue_size: 0,
        _reserved: [0; 2],
    };

    pub const fn is_present(&self) -> bool {
        self.address != 0
    }

    /// Pack 8-bit channels into whatever layout this framebuffer actually uses.
    pub const fn encode(&self, r: u8, g: u8, b: u8) -> u32 {
        place(r, self.red_size, self.red_shift)
            | place(g, self.green_size, self.green_shift)
            | place(b, self.blue_size, self.blue_shift)
    }
}

/// Narrow an 8-bit channel to `size` bits and move it into position.
const fn place(value: u8, size: u8, shift: u8) -> u32 {
    if size == 0 {
        return 0;
    }
    ((value as u32) >> (8 - size)) << shift
}

/// Half-open physical range `[start, end)`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MemoryRegion {
    pub start: u64,
    pub end: u64,
    pub kind: MemoryKind,
}

impl MemoryRegion {
    pub const fn len(&self) -> u64 {
        self.end - self.start
    }

    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// What the kernel is allowed to do with a region.
///
/// Deliberately coarser than UEFI's memory types: the kernel only cares about
/// "can I hand this to the frame allocator, and if not yet, when?".
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryKind {
    /// Free for the frame allocator immediately.
    Usable = 0,
    /// The bootloader's own image, pool and stack. Reclaimable only once the
    /// kernel stops using the page tables the bootloader built.
    Bootloader = 1,
    /// The loaded kernel image and the stack it is running on. Never reclaim.
    KernelAndStack = 2,
    /// MMIO for the framebuffer. Never treat as RAM.
    Framebuffer = 3,
    /// The PML4 and friends the bootloader built. Reclaimable with `Bootloader`.
    PageTables = 4,
    /// ACPI tables; reclaimable after they have been parsed and copied.
    AcpiReclaimable = 5,
    /// ACPI non-volatile storage. Never reclaim.
    AcpiNvs = 6,
    /// UEFI runtime services code and data. Never reclaim.
    UefiRuntime = 7,
    /// Firmware-reserved or MMIO.
    Reserved = 8,
    /// Firmware reported this as faulty.
    BadMemory = 9,
    /// The `BootInfo` struct and the region array it points at. Distinct from
    /// `Bootloader` precisely so reclaiming that does not free these, which the
    /// kernel is still reading long afterwards.
    BootInfo = 10,
    /// The ring-3 program the bootloader read off the ESP. Same argument again:
    /// the kernel reads it after `reclaim` has run.
    Initrd = 11,
}

impl MemoryKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Usable => "usable",
            Self::Bootloader => "bootloader",
            Self::KernelAndStack => "kernel+stack",
            Self::Framebuffer => "framebuffer",
            Self::PageTables => "page tables",
            Self::AcpiReclaimable => "acpi reclaim",
            Self::AcpiNvs => "acpi nvs",
            Self::UefiRuntime => "uefi runtime",
            Self::Reserved => "reserved",
            Self::BadMemory => "bad memory",
            Self::BootInfo => "boot info",
            Self::Initrd => "initrd",
        }
    }
}
