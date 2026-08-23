//! `EFI_MEMORY_DESCRIPTOR` and the memory map.

use core::mem::offset_of;

/// `EFI_MEMORY_TYPE`.
///
/// Modelled as a newtype rather than a Rust enum because the range from
/// `0x8000_0000` up is explicitly reserved for the OS loader to define, and this
/// bootloader uses it to label its own allocations so they can be recognised in
/// the memory map after `ExitBootServices`. An exhaustive enum could not
/// represent that without lying.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MemoryType(pub u32);

impl MemoryType {
    pub const RESERVED: Self = Self(0);
    pub const LOADER_CODE: Self = Self(1);
    pub const LOADER_DATA: Self = Self(2);
    pub const BOOT_SERVICES_CODE: Self = Self(3);
    pub const BOOT_SERVICES_DATA: Self = Self(4);
    pub const RUNTIME_SERVICES_CODE: Self = Self(5);
    pub const RUNTIME_SERVICES_DATA: Self = Self(6);
    pub const CONVENTIONAL: Self = Self(7);
    pub const UNUSABLE: Self = Self(8);
    pub const ACPI_RECLAIM: Self = Self(9);
    pub const ACPI_NVS: Self = Self(10);
    pub const MMIO: Self = Self(11);
    pub const MMIO_PORT_SPACE: Self = Self(12);
    pub const PAL_CODE: Self = Self(13);
    pub const PERSISTENT: Self = Self(14);
    pub const UNACCEPTED: Self = Self(15);

    /// First OS-defined type, per UEFI 2.10 §7.2.
    pub const OS_DEFINED_BASE: u32 = 0x8000_0000;

    pub const fn custom(n: u32) -> Self {
        Self(Self::OS_DEFINED_BASE + n)
    }
}

/// `EFI_ALLOCATE_TYPE`. Genuinely closed, so a real enum fits.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AllocateType {
    AnyPages = 0,
    MaxAddress = 1,
    Address = 2,
}

/// `EFI_MEMORY_DESCRIPTOR`.
///
/// Never stride an array of these by `size_of::<MemoryDescriptor>()`. The
/// firmware reports its own `descriptor_size` from `GetMemoryMap`, it is
/// permitted to be larger than this struct, and on some firmware it is.
/// [`MemoryMap`] exists so that mistake is hard to write.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MemoryDescriptor {
    pub ty: MemoryType,
    pub _pad: u32,
    pub physical_start: u64,
    pub virtual_start: u64,
    pub page_count: u64,
    pub attribute: u64,
}

const _: () = assert!(offset_of!(MemoryDescriptor, physical_start) == 0x08);
const _: () = assert!(offset_of!(MemoryDescriptor, page_count) == 0x18);
const _: () = assert!(size_of::<MemoryDescriptor>() == 40);

impl MemoryDescriptor {
    pub const fn end(&self) -> u64 {
        self.physical_start + self.page_count * 4096
    }
}

/// A memory map buffer plus the stride the firmware told us to use.
#[derive(Clone, Copy)]
pub struct MemoryMap {
    pub buffer: *const u8,
    pub size: usize,
    pub descriptor_size: usize,
    pub key: usize,
}

impl MemoryMap {
    pub const fn len(&self) -> usize {
        // `descriptor_size` is only zero if the map was never fetched.
        match self.size.checked_div(self.descriptor_size) {
            Some(count) => count,
            None => 0,
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// # Safety
    /// The backing buffer must still hold the map this was built from.
    pub unsafe fn iter(&self) -> impl Iterator<Item = &MemoryDescriptor> {
        let base = self.buffer;
        let stride = self.descriptor_size;
        (0..self.len()).map(move |i| unsafe { &*(base.add(i * stride) as *const MemoryDescriptor) })
    }
}
