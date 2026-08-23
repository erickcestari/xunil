//! Hand-written UEFI bindings, covering exactly the slice of the firmware
//! interface this bootloader calls.
//!
//! Two rules keep this honest:
//!
//! 1. **Every table declares all of its fields, in specification order.** Fields
//!    we never call are `usize` placeholders named after the real function, so
//!    the offsets of the ones we do call stay correct and the table remains
//!    auditable against the spec.
//! 2. **Offsets are asserted, not assumed.** Each module ends with
//!    `const _: () = assert!(offset_of!(..) == ..)` lines taken from UEFI 2.10.
//!    A layout mistake becomes a compile error rather than a jump into the
//!    middle of an unrelated firmware routine.
//!
//! All firmware entry points are `extern "efiapi"`, which on x86-64 is the
//! Microsoft x64 convention: arguments in `rcx, rdx, r8, r9` then the stack,
//! with 32 bytes of shadow space reserved by the caller. That is nothing like
//! SysV, which is exactly why the annotation is not optional.

// These bindings declare more of the UEFI interface than this bootloader calls,
// on purpose. Placeholder fields in the function tables are what make the
// offsets of the entries we *do* call correct, and a half-declared enum of
// status or memory-type codes is worse than no enum: the next person adds the
// missing variant with a guessed value. Completeness is the feature here.
#![allow(dead_code)]

pub mod boot_services;
pub mod file;
pub mod gop;
pub mod memory;
pub mod system;
pub mod text;

use core::ffi::c_void;

pub type Handle = *mut c_void;
pub type Char16 = u16;

/// UEFI marks errors by setting the top bit of a `UINTN`.
const ERROR_BIT: usize = 1 << (usize::BITS - 1);

/// `EFI_STATUS`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Status(pub usize);

impl Status {
    pub const SUCCESS: Self = Self(0);

    pub const LOAD_ERROR: Self = Self(ERROR_BIT | 1);
    pub const INVALID_PARAMETER: Self = Self(ERROR_BIT | 2);
    pub const UNSUPPORTED: Self = Self(ERROR_BIT | 3);
    pub const BAD_BUFFER_SIZE: Self = Self(ERROR_BIT | 4);
    pub const BUFFER_TOO_SMALL: Self = Self(ERROR_BIT | 5);
    pub const NOT_READY: Self = Self(ERROR_BIT | 6);
    pub const DEVICE_ERROR: Self = Self(ERROR_BIT | 7);
    pub const OUT_OF_RESOURCES: Self = Self(ERROR_BIT | 9);
    pub const NOT_FOUND: Self = Self(ERROR_BIT | 14);

    pub const fn is_success(self) -> bool {
        self.0 == 0
    }

    pub const fn is_error(self) -> bool {
        self.0 & ERROR_BIT != 0
    }

    pub const fn ok(self) -> Result<(), Status> {
        if self.is_success() { Ok(()) } else { Err(self) }
    }

    /// Best-effort name for the handful of codes worth reading on a serial line.
    pub const fn name(self) -> &'static str {
        match self.0 & !ERROR_BIT {
            _ if !self.is_error() && self.0 != 0 => "warning",
            0 => "success",
            1 => "load error",
            2 => "invalid parameter",
            3 => "unsupported",
            4 => "bad buffer size",
            5 => "buffer too small",
            6 => "not ready",
            7 => "device error",
            8 => "write protected",
            9 => "out of resources",
            14 => "not found",
            _ => "unknown",
        }
    }
}

impl core::fmt::Debug for Status {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} ({:#x})", self.name(), self.0)
    }
}

/// `EFI_GUID`. The first three fields are little-endian integers and the last is
/// a byte array, which is why the canonical text form scrambles the way it does.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

impl Guid {
    pub const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        Self { d1, d2, d3, d4 }
    }
}

/// `EFI_TABLE_HEADER`, the 24-byte prefix on every UEFI table.
#[repr(C)]
#[derive(Debug)]
pub struct TableHeader {
    pub signature: u64,
    pub revision: u32,
    pub header_size: u32,
    pub crc32: u32,
    pub _reserved: u32,
}

const _: () = assert!(size_of::<TableHeader>() == 24);
const _: () = assert!(size_of::<Guid>() == 16);
const _: () = assert!(size_of::<Status>() == size_of::<usize>());

/// Encode an ASCII string as a NUL-terminated UTF-16 buffer.
///
/// UEFI speaks `CHAR16` everywhere and we have no allocator, so callers supply
/// the buffer. Returns the slice actually written, including the terminator.
/// Non-ASCII bytes become `?` — this is for boot diagnostics, not text
/// processing.
pub fn ascii_to_ucs2<'a>(s: &str, buf: &'a mut [Char16]) -> &'a [Char16] {
    let mut n = 0;
    for b in s.bytes() {
        if n + 1 >= buf.len() {
            break;
        }
        buf[n] = if b.is_ascii() {
            b as Char16
        } else {
            b'?' as Char16
        };
        n += 1;
    }
    buf[n] = 0;
    &buf[..=n]
}
