//! `EFI_BOOT_SERVICES`.
//!
//! Offsets are the whole game here: a function pointer read from the wrong slot
//! calls something entirely unrelated with our arguments. Every field is
//! declared in specification order, and the ones we call have their offsets
//! asserted at compile time.

use core::ffi::c_void;
use core::mem::offset_of;

use super::memory::{AllocateType, MemoryDescriptor, MemoryMap, MemoryType};
use super::{Char16, Guid, Handle, Status, TableHeader};

#[repr(C)]
pub struct BootServices {
    pub hdr: TableHeader,

    // Task priority services
    _raise_tpl: usize,
    _restore_tpl: usize,

    // Memory services
    pub allocate_pages:
        extern "efiapi" fn(AllocateType, MemoryType, pages: usize, addr: *mut u64) -> Status,
    pub free_pages: extern "efiapi" fn(addr: u64, pages: usize) -> Status,
    pub get_memory_map: extern "efiapi" fn(
        size: *mut usize,
        map: *mut MemoryDescriptor,
        key: *mut usize,
        descriptor_size: *mut usize,
        descriptor_version: *mut u32,
    ) -> Status,
    pub allocate_pool: extern "efiapi" fn(MemoryType, size: usize, buf: *mut *mut u8) -> Status,
    pub free_pool: extern "efiapi" fn(buf: *mut u8) -> Status,

    // Event and timer services
    _create_event: usize,
    _set_timer: usize,
    _wait_for_event: usize,
    _signal_event: usize,
    _close_event: usize,
    _check_event: usize,

    // Protocol handler services
    _install_protocol_interface: usize,
    _reinstall_protocol_interface: usize,
    _uninstall_protocol_interface: usize,
    pub handle_protocol: extern "efiapi" fn(Handle, *const Guid, out: *mut *mut c_void) -> Status,
    _reserved: usize,
    _register_protocol_notify: usize,
    _locate_handle: usize,
    _locate_device_path: usize,
    _install_configuration_table: usize,

    // Image services
    _load_image: usize,
    _start_image: usize,
    _exit: usize,
    _unload_image: usize,
    pub exit_boot_services: extern "efiapi" fn(image: Handle, map_key: usize) -> Status,

    // Miscellaneous services
    _get_next_monotonic_count: usize,
    pub stall: extern "efiapi" fn(microseconds: usize) -> Status,
    pub set_watchdog_timer: extern "efiapi" fn(
        timeout: usize,
        code: u64,
        data_size: usize,
        data: *const Char16,
    ) -> Status,

    // Driver support services
    _connect_controller: usize,
    _disconnect_controller: usize,

    // Open and close protocol services
    _open_protocol: usize,
    _close_protocol: usize,
    _open_protocol_information: usize,

    // Library services
    _protocols_per_handle: usize,
    _locate_handle_buffer: usize,
    pub locate_protocol:
        extern "efiapi" fn(*const Guid, registration: *mut c_void, out: *mut *mut c_void) -> Status,
    _install_multiple_protocol_interfaces: usize,
    _uninstall_multiple_protocol_interfaces: usize,

    // 32-bit CRC services
    _calculate_crc32: usize,

    // Miscellaneous services
    _copy_mem: usize,
    _set_mem: usize,
    _create_event_ex: usize,
}

// UEFI 2.10, EFI_BOOT_SERVICES. Spot-checked at the start, middle and end of the
// table so a single inserted or dropped field cannot slip through.
const _: () = assert!(offset_of!(BootServices, allocate_pages) == 0x28);
const _: () = assert!(offset_of!(BootServices, get_memory_map) == 0x38);
const _: () = assert!(offset_of!(BootServices, handle_protocol) == 0x98);
const _: () = assert!(offset_of!(BootServices, exit_boot_services) == 0xe8);
const _: () = assert!(offset_of!(BootServices, set_watchdog_timer) == 0x100);
const _: () = assert!(offset_of!(BootServices, locate_protocol) == 0x140);
const _: () = assert!(size_of::<BootServices>() == 0x178);

/// How much slack to leave when sizing the memory map buffer.
///
/// Allocating the buffer itself splits a free region, which adds descriptors to
/// the very map we are about to fetch. Asking for exactly the reported size is
/// therefore a race you lose intermittently.
const MEMORY_MAP_SLACK: usize = 8;

impl BootServices {
    pub fn allocate_pages(&self, ty: MemoryType, pages: usize) -> Result<u64, Status> {
        let mut addr = 0u64;
        (self.allocate_pages)(AllocateType::AnyPages, ty, pages, &mut addr).ok()?;
        Ok(addr)
    }

    /// Allocate `bytes` rounded up to whole pages.
    pub fn allocate_bytes(&self, ty: MemoryType, bytes: usize) -> Result<(u64, usize), Status> {
        let pages = bytes.div_ceil(4096);
        let addr = self.allocate_pages(ty, pages)?;
        Ok((addr, pages))
    }

    pub fn free_pages(&self, addr: u64, pages: usize) -> Result<(), Status> {
        (self.free_pages)(addr, pages).ok()
    }

    pub fn disable_watchdog(&self) -> Result<(), Status> {
        (self.set_watchdog_timer)(0, 0, 0, core::ptr::null()).ok()
    }

    /// Query a protocol installed on a specific handle.
    ///
    /// # Safety
    /// `P` must be the type the given GUID names.
    pub unsafe fn handle_protocol<P>(&self, handle: Handle, guid: &Guid) -> Result<*mut P, Status> {
        let mut out: *mut c_void = core::ptr::null_mut();
        (self.handle_protocol)(handle, guid, &mut out).ok()?;
        Ok(out.cast())
    }

    /// Find the first handle in the system exposing a protocol.
    ///
    /// # Safety
    /// `P` must be the type the given GUID names.
    pub unsafe fn locate_protocol<P>(&self, guid: &Guid) -> Result<*mut P, Status> {
        let mut out: *mut c_void = core::ptr::null_mut();
        (self.locate_protocol)(guid, core::ptr::null_mut(), &mut out).ok()?;
        Ok(out.cast())
    }

    /// Fetch the memory map into a caller-provided buffer.
    ///
    /// Returns `Err(BUFFER_TOO_SMALL)` with `*size` updated when the buffer is
    /// too small, which is the documented way to size it.
    pub fn get_memory_map(&self, buffer: &mut [u8]) -> Result<MemoryMap, (Status, usize)> {
        let mut size = buffer.len();
        let mut key = 0usize;
        let mut descriptor_size = 0usize;
        let mut descriptor_version = 0u32;

        let status = (self.get_memory_map)(
            &mut size,
            buffer.as_mut_ptr().cast(),
            &mut key,
            &mut descriptor_size,
            &mut descriptor_version,
        );

        if status.is_error() {
            return Err((status, size));
        }
        Ok(MemoryMap {
            buffer: buffer.as_ptr(),
            size,
            descriptor_size,
            key,
        })
    }

    /// Size a buffer big enough for the memory map, with slack for the growth
    /// that allocating the buffer itself causes.
    pub fn memory_map_size(&self) -> Result<usize, Status> {
        let mut size = 0usize;
        let mut key = 0usize;
        let mut descriptor_size = 0usize;
        let mut descriptor_version = 0u32;
        let status = (self.get_memory_map)(
            &mut size,
            core::ptr::null_mut(),
            &mut key,
            &mut descriptor_size,
            &mut descriptor_version,
        );
        match status {
            Status::BUFFER_TOO_SMALL => Ok(size + MEMORY_MAP_SLACK * descriptor_size.max(64)),
            s if s.is_success() => Ok(size),
            s => Err(s),
        }
    }
}
