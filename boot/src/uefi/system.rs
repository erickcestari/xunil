//! `EFI_SYSTEM_TABLE` and the configuration table.

use core::ffi::c_void;
use core::mem::offset_of;

use super::boot_services::BootServices;
use super::text::SimpleTextOutput;
use super::{Char16, Guid, Handle, TableHeader};

/// `EFI_CONFIGURATION_TABLE`: the firmware's list of "here is where I put that".
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ConfigurationTable {
    pub vendor_guid: Guid,
    pub vendor_table: *mut c_void,
}

const _: () = assert!(size_of::<ConfigurationTable>() == 24);

/// ACPI 2.0+ RSDP, `EFI_ACPI_TABLE_GUID`.
pub const ACPI2_GUID: Guid = Guid::new(
    0x8868_e871,
    0xe4f1,
    0x11d3,
    [0xbc, 0x22, 0x00, 0x80, 0xc7, 0x3c, 0x88, 0x81],
);

/// ACPI 1.0 RSDP, `ACPI_TABLE_GUID`. Only used if 2.0 is absent.
pub const ACPI1_GUID: Guid = Guid::new(
    0xeb9d_2d30,
    0x2d88,
    0x11d3,
    [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d],
);

#[repr(C)]
pub struct SystemTable {
    pub hdr: TableHeader,

    pub firmware_vendor: *const Char16,
    pub firmware_revision: u32,
    // 4 bytes of padding here: `firmware_revision` is a UINT32 and the next
    // field is pointer-aligned. repr(C) inserts it for us.
    pub console_in_handle: Handle,
    pub con_in: *mut c_void,
    pub console_out_handle: Handle,
    pub con_out: *mut SimpleTextOutput,
    pub standard_error_handle: Handle,
    pub std_err: *mut SimpleTextOutput,

    pub runtime_services: *mut c_void,
    pub boot_services: *mut BootServices,

    pub number_of_table_entries: usize,
    pub configuration_table: *mut ConfigurationTable,
}

// UEFI 2.10, EFI_SYSTEM_TABLE.
const _: () = assert!(offset_of!(SystemTable, con_out) == 0x40);
const _: () = assert!(offset_of!(SystemTable, boot_services) == 0x60);
const _: () = assert!(offset_of!(SystemTable, configuration_table) == 0x70);

impl SystemTable {
    /// # Safety
    /// Only valid before `ExitBootServices`.
    pub unsafe fn boot_services(&self) -> &BootServices {
        unsafe { &*self.boot_services }
    }

    /// # Safety
    /// Only valid before `ExitBootServices`.
    pub unsafe fn config_tables(&self) -> &[ConfigurationTable] {
        unsafe {
            core::slice::from_raw_parts(self.configuration_table, self.number_of_table_entries)
        }
    }

    /// Physical address of the ACPI RSDP, preferring the 2.0 table.
    ///
    /// # Safety
    /// Only valid before `ExitBootServices`.
    pub unsafe fn find_rsdp(&self) -> Option<u64> {
        let tables = unsafe { self.config_tables() };
        let find = |guid: Guid| {
            tables
                .iter()
                .find(|t| t.vendor_guid == guid)
                .map(|t| t.vendor_table as u64)
        };
        find(ACPI2_GUID).or_else(|| find(ACPI1_GUID))
    }
}
