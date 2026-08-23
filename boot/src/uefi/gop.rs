//! `EFI_GRAPHICS_OUTPUT_PROTOCOL`.

use core::mem::offset_of;

use super::{Guid, Status};

pub const GOP_GUID: Guid = Guid::new(
    0x9042_a9de,
    0x23dc,
    0x4a38,
    [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a],
);

/// `EFI_GRAPHICS_PIXEL_FORMAT`.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PixelFormat {
    /// 8 bits each, red in the low byte.
    RedGreenBlueReserved = 0,
    /// 8 bits each, blue in the low byte. This is what OVMF reports.
    BlueGreenRedReserved = 1,
    /// Channel positions given by `PixelBitmask`.
    BitMask = 2,
    /// No linear framebuffer at all; only `Blt` works. Unusable for us.
    BltOnly = 3,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PixelBitmask {
    pub red: u32,
    pub green: u32,
    pub blue: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ModeInfo {
    pub version: u32,
    pub horizontal_resolution: u32,
    pub vertical_resolution: u32,
    pub pixel_format: u32,
    pub pixel_information: PixelBitmask,
    pub pixels_per_scan_line: u32,
}

const _: () = assert!(size_of::<ModeInfo>() == 36);
const _: () = assert!(offset_of!(ModeInfo, pixels_per_scan_line) == 32);

#[repr(C)]
#[derive(Debug)]
pub struct GopMode {
    pub max_mode: u32,
    pub mode: u32,
    pub info: *const ModeInfo,
    pub size_of_info: usize,
    pub framebuffer_base: u64,
    pub framebuffer_size: usize,
}

const _: () = assert!(offset_of!(GopMode, framebuffer_base) == 0x18);

#[repr(C)]
pub struct GraphicsOutput {
    pub query_mode: extern "efiapi" fn(
        *mut GraphicsOutput,
        mode: u32,
        size_of_info: *mut usize,
        info: *mut *const ModeInfo,
    ) -> Status,
    pub set_mode: extern "efiapi" fn(*mut GraphicsOutput, mode: u32) -> Status,
    _blt: usize,
    pub mode: *mut GopMode,
}

const _: () = assert!(offset_of!(GraphicsOutput, mode) == 0x18);

impl ModeInfo {
    pub const fn format(&self) -> Option<PixelFormat> {
        Some(match self.pixel_format {
            0 => PixelFormat::RedGreenBlueReserved,
            1 => PixelFormat::BlueGreenRedReserved,
            2 => PixelFormat::BitMask,
            3 => PixelFormat::BltOnly,
            _ => return None,
        })
    }

    /// Channel `(shift, size)` triples as `(red, green, blue)`.
    ///
    /// Returns `None` for `BltOnly`, which has no linear framebuffer to describe,
    /// and for bitmasks with non-contiguous bits — nothing real produces those,
    /// and guessing would be worse than refusing.
    pub fn channels(&self) -> Option<[(u8, u8); 3]> {
        match self.format()? {
            PixelFormat::RedGreenBlueReserved => Some([(0, 8), (8, 8), (16, 8)]),
            PixelFormat::BlueGreenRedReserved => Some([(16, 8), (8, 8), (0, 8)]),
            PixelFormat::BitMask => {
                let m = &self.pixel_information;
                Some([
                    decode_mask(m.red)?,
                    decode_mask(m.green)?,
                    decode_mask(m.blue)?,
                ])
            }
            PixelFormat::BltOnly => None,
        }
    }
}

/// Turn a contiguous channel mask into `(shift, bit count)`.
fn decode_mask(mask: u32) -> Option<(u8, u8)> {
    if mask == 0 {
        return Some((0, 0));
    }
    let shift = mask.trailing_zeros();
    let size = (mask >> shift).trailing_ones();
    // Reject holes: after removing the run we should have nothing left.
    if mask >> shift >> size != 0 {
        return None;
    }
    Some((shift as u8, size as u8))
}

impl GraphicsOutput {
    /// # Safety
    /// `self` must be the firmware's live protocol instance.
    pub unsafe fn current_mode(&self) -> &GopMode {
        unsafe { &*self.mode }
    }

    /// # Safety
    /// `self` must be the firmware's live protocol instance.
    pub unsafe fn mode_info(&self, index: u32) -> Option<ModeInfo> {
        let mut size = 0usize;
        let mut info: *const ModeInfo = core::ptr::null();
        let this = self as *const _ as *mut GraphicsOutput;
        if (self.query_mode)(this, index, &mut size, &mut info).is_error() || info.is_null() {
            return None;
        }
        Some(unsafe { *info })
    }

    /// Switch to `width`x`height` if the firmware offers it, otherwise stay put.
    ///
    /// Returns whether a mode change actually happened. Failing to find the
    /// preferred resolution is not an error: the current mode is always usable.
    ///
    /// # Safety
    /// `self` must be the firmware's live protocol instance.
    pub unsafe fn set_preferred_mode(&mut self, width: u32, height: u32) -> bool {
        let max = unsafe { self.current_mode() }.max_mode;
        for index in 0..max {
            let Some(info) = (unsafe { self.mode_info(index) }) else {
                continue;
            };
            if info.horizontal_resolution == width
                && info.vertical_resolution == height
                && info.format() != Some(PixelFormat::BltOnly)
            {
                return (self.set_mode)(self, index).is_success();
            }
        }
        false
    }
}
