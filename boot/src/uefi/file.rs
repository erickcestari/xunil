//! Getting at files on the ESP: `EFI_LOADED_IMAGE_PROTOCOL` →
//! `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL` → `EFI_FILE_PROTOCOL`.
//!
//! The chain matters: `LoadedImage` tells us which device we were loaded from,
//! so the kernel is read off the same volume as the bootloader rather than
//! whichever filesystem the firmware happens to enumerate first.

use core::ffi::c_void;
use core::mem::offset_of;

use super::{Char16, Guid, Handle, Status};

pub const LOADED_IMAGE_GUID: Guid = Guid::new(
    0x5b1b_31a1,
    0x9562,
    0x11d2,
    [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
);

pub const SIMPLE_FILE_SYSTEM_GUID: Guid = Guid::new(
    0x964e_5b22,
    0x6459,
    0x11d2,
    [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
);

pub const FILE_INFO_GUID: Guid = Guid::new(
    0x0957_6e92,
    0x6d3f,
    0x11d2,
    [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
);

pub const FILE_MODE_READ: u64 = 0x0000_0000_0000_0001;

#[repr(C)]
pub struct LoadedImage {
    pub revision: u32,
    // padding to pointer alignment
    pub parent_handle: Handle,
    pub system_table: *mut c_void,
    pub device_handle: Handle,
    pub file_path: *mut c_void,
    _reserved: *mut c_void,
    pub load_options_size: u32,
    pub load_options: *mut c_void,
    pub image_base: *mut c_void,
    pub image_size: u64,
    pub image_code_type: u32,
    pub image_data_type: u32,
    _unload: usize,
}

const _: () = assert!(offset_of!(LoadedImage, device_handle) == 0x18);
const _: () = assert!(offset_of!(LoadedImage, image_base) == 0x40);
const _: () = assert!(offset_of!(LoadedImage, image_size) == 0x48);

#[repr(C)]
pub struct SimpleFileSystem {
    pub revision: u64,
    pub open_volume: extern "efiapi" fn(*mut SimpleFileSystem, root: *mut *mut File) -> Status,
}

const _: () = assert!(offset_of!(SimpleFileSystem, open_volume) == 0x08);

#[repr(C)]
pub struct File {
    pub revision: u64,
    pub open: extern "efiapi" fn(
        *mut File,
        new_handle: *mut *mut File,
        name: *const Char16,
        open_mode: u64,
        attributes: u64,
    ) -> Status,
    pub close: extern "efiapi" fn(*mut File) -> Status,
    _delete: usize,
    pub read: extern "efiapi" fn(*mut File, size: *mut usize, buf: *mut u8) -> Status,
    _write: usize,
    _get_position: usize,
    pub set_position: extern "efiapi" fn(*mut File, position: u64) -> Status,
    pub get_info: extern "efiapi" fn(
        *mut File,
        information_type: *const Guid,
        size: *mut usize,
        buf: *mut u8,
    ) -> Status,
    _set_info: usize,
    _flush: usize,
    // Revision 2 additions; present in the struct regardless of revision.
    _open_ex: usize,
    _read_ex: usize,
    _write_ex: usize,
    _flush_ex: usize,
}

const _: () = assert!(offset_of!(File, open) == 0x08);
const _: () = assert!(offset_of!(File, read) == 0x20);
const _: () = assert!(offset_of!(File, get_info) == 0x40);

/// `EFI_TIME`, 16 bytes. Declared only so `FileInfo` has the right shape.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Time {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub _pad1: u8,
    pub nanosecond: u32,
    pub time_zone: i16,
    pub daylight: u8,
    pub _pad2: u8,
}

const _: () = assert!(size_of::<Time>() == 16);

/// `EFI_FILE_INFO`, minus the trailing variable-length name.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FileInfo {
    pub size: u64,
    pub file_size: u64,
    pub physical_size: u64,
    pub create_time: Time,
    pub last_access_time: Time,
    pub modification_time: Time,
    pub attribute: u64,
    // CHAR16 file_name[] follows.
}

const _: () = assert!(offset_of!(FileInfo, file_size) == 0x08);
const _: () = assert!(size_of::<FileInfo>() == 0x50);

impl File {
    /// Open a path relative to this directory, read-only.
    ///
    /// # Safety
    /// `self` must be a live firmware file handle.
    pub unsafe fn open(&mut self, path: &[Char16]) -> Result<*mut File, Status> {
        let mut out: *mut File = core::ptr::null_mut();
        (self.open)(self, &mut out, path.as_ptr(), FILE_MODE_READ, 0).ok()?;
        Ok(out)
    }

    /// # Safety
    /// `self` must be a live firmware file handle.
    pub unsafe fn info(&mut self) -> Result<FileInfo, Status> {
        // FileInfo is followed by a variable-length name; give the firmware room
        // for it or it returns BUFFER_TOO_SMALL forever.
        let mut buf = [0u8; size_of::<FileInfo>() + 512];
        let mut size = buf.len();
        (self.get_info)(self, &FILE_INFO_GUID, &mut size, buf.as_mut_ptr()).ok()?;
        Ok(unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const FileInfo) })
    }

    /// Read up to `buf.len()` bytes, returning how many were read.
    ///
    /// # Safety
    /// `self` must be a live firmware file handle.
    pub unsafe fn read(&mut self, buf: &mut [u8]) -> Result<usize, Status> {
        let mut size = buf.len();
        (self.read)(self, &mut size, buf.as_mut_ptr()).ok()?;
        Ok(size)
    }

    /// # Safety
    /// `self` must be a live firmware file handle.
    pub unsafe fn close(&mut self) {
        let _ = (self.close)(self);
    }
}
