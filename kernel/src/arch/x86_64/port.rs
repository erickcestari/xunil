//! Port-mapped I/O.
//!
//! Wrapped in a typed newtype rather than exposing raw `in`/`out` so call sites
//! read as `LINE_STATUS.read()` instead of a wall of inline assembly, and so the
//! operand width is chosen by the type rather than by remembering to write `al`
//! versus `ax`.

use core::marker::PhantomData;

pub trait PortValue: Copy {
    /// # Safety
    /// Reading a port can have arbitrary side effects on the device behind it.
    unsafe fn read(port: u16) -> Self;
    /// # Safety
    /// Writing a port can have arbitrary side effects on the device behind it.
    unsafe fn write(port: u16, value: Self);
}

impl PortValue for u8 {
    unsafe fn read(port: u16) -> Self {
        let value: u8;
        unsafe {
            core::arch::asm!("in al, dx", out("al") value, in("dx") port, options(nomem, nostack, preserves_flags));
        }
        value
    }

    unsafe fn write(port: u16, value: Self) {
        unsafe {
            core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
        }
    }
}

impl PortValue for u16 {
    unsafe fn read(port: u16) -> Self {
        let value: u16;
        unsafe {
            core::arch::asm!("in ax, dx", out("ax") value, in("dx") port, options(nomem, nostack, preserves_flags));
        }
        value
    }

    unsafe fn write(port: u16, value: Self) {
        unsafe {
            core::arch::asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack, preserves_flags));
        }
    }
}

impl PortValue for u32 {
    unsafe fn read(port: u16) -> Self {
        let value: u32;
        unsafe {
            core::arch::asm!("in eax, dx", out("eax") value, in("dx") port, options(nomem, nostack, preserves_flags));
        }
        value
    }

    unsafe fn write(port: u16, value: Self) {
        unsafe {
            core::arch::asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags));
        }
    }
}

#[derive(Clone, Copy)]
pub struct Port<T: PortValue> {
    port: u16,
    _value: PhantomData<T>,
}

impl<T: PortValue> Port<T> {
    pub const fn new(port: u16) -> Self {
        Self {
            port,
            _value: PhantomData,
        }
    }

    /// # Safety
    /// See [`PortValue::read`].
    pub unsafe fn read(&self) -> T {
        unsafe { T::read(self.port) }
    }

    /// # Safety
    /// See [`PortValue::write`].
    pub unsafe fn write(&self, value: T) {
        unsafe { T::write(self.port, value) }
    }
}
