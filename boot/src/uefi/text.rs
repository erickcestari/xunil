//! `EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL`.
//!
//! Only used for the first line or two, before the serial port is up and while
//! the firmware still owns the screen. It dies at `ExitBootServices`.

use core::mem::offset_of;

use super::{Char16, Status, ascii_to_ucs2};

#[repr(C)]
pub struct SimpleTextOutput {
    pub reset: extern "efiapi" fn(*mut SimpleTextOutput, extended: bool) -> Status,
    pub output_string: extern "efiapi" fn(*mut SimpleTextOutput, *const Char16) -> Status,
    _test_string: usize,
    _query_mode: usize,
    _set_mode: usize,
    _set_attribute: usize,
    pub clear_screen: extern "efiapi" fn(*mut SimpleTextOutput) -> Status,
    _set_cursor_position: usize,
    _enable_cursor: usize,
    _mode: usize,
}

const _: () = assert!(offset_of!(SimpleTextOutput, output_string) == 0x08);
const _: () = assert!(offset_of!(SimpleTextOutput, clear_screen) == 0x30);

impl SimpleTextOutput {
    /// Print an ASCII string. Silently truncates past 255 characters — this is a
    /// boot banner, not a logging facility.
    ///
    /// # Safety
    /// `self` must be the firmware's live protocol instance.
    pub unsafe fn print(&mut self, s: &str) {
        let mut buf = [0u16; 256];
        let encoded = ascii_to_ucs2(s, &mut buf);
        let _ = (self.output_string)(self, encoded.as_ptr());
    }
}
