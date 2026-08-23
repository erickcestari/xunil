//! A 16550 UART on COM1, for boot diagnostics.
//!
//! This is deliberately a separate implementation from the kernel's. They share
//! an init sequence but nothing else: this one is write-only, lock-free, and its
//! whole job is to keep working across `ExitBootServices`, when every firmware
//! console is gone and there is no other way to see what happened. The kernel's
//! grows locking and a shared console; merging them would couple two things with
//! nothing in common but a chip.

use core::fmt::{self, Write};

const COM1: u16 = 0x3f8;

const DATA: u16 = 0;
const INT_ENABLE: u16 = 1;
const DIVISOR_LO: u16 = 0;
const DIVISOR_HI: u16 = 1;
const FIFO_CTRL: u16 = 2;
const LINE_CTRL: u16 = 3;
const MODEM_CTRL: u16 = 4;
const LINE_STATUS: u16 = 5;

const LSR_TRANSMIT_EMPTY: u8 = 1 << 5;

unsafe fn outb(port: u16, value: u8) {
    unsafe {
        core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags))
    }
}

unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe {
        core::arch::asm!("in al, dx", out("al") value, in("dx") port, options(nomem, nostack, preserves_flags))
    }
    value
}

pub struct Serial {
    base: u16,
}

pub static mut SERIAL: Serial = Serial { base: COM1 };

impl Serial {
    /// Bring up the port at 115200 8N1 and prove it responds.
    ///
    /// Returns `false` if the loopback check fails, which means there is no UART
    /// here. Callers keep going regardless: losing the log is bad, refusing to
    /// boot over it is worse.
    pub fn init(&mut self) -> bool {
        unsafe {
            outb(self.base + INT_ENABLE, 0x00); // no interrupts, we poll
            outb(self.base + LINE_CTRL, 0x80); // DLAB: the next two ports are the divisor
            outb(self.base + DIVISOR_LO, 0x01); // 115200 baud
            outb(self.base + DIVISOR_HI, 0x00);
            outb(self.base + LINE_CTRL, 0x03); // 8 bits, no parity, one stop bit
            outb(self.base + FIFO_CTRL, 0xc7); // enable + clear FIFOs, 14-byte trigger
            outb(self.base + MODEM_CTRL, 0x0b); // DTR, RTS, OUT2

            // Loop the transmitter back to the receiver and check a byte returns.
            outb(self.base + MODEM_CTRL, 0x1e);
            outb(self.base + DATA, 0xae);
            let echoed = inb(self.base + DATA);
            outb(self.base + MODEM_CTRL, 0x0f); // back to normal operation
            echoed == 0xae
        }
    }

    pub fn write_byte(&mut self, byte: u8) {
        unsafe {
            while inb(self.base + LINE_STATUS) & LSR_TRANSMIT_EMPTY == 0 {
                core::hint::spin_loop();
            }
            outb(self.base + DATA, byte);
        }
    }
}

impl Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            // Terminals on the other end of a serial line want CRLF.
            if byte == b'\n' {
                self.write_byte(b'\r');
            }
            self.write_byte(byte);
        }
        Ok(())
    }
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments<'_>) {
    // The bootloader is single-threaded with interrupts disabled by the
    // firmware's handoff contract, so there is no one to race with.
    let serial = unsafe { &mut *core::ptr::addr_of_mut!(SERIAL) };
    let _ = serial.write_fmt(args);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::serial::_print(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => { $crate::print!("{}\n", format_args!($($arg)*)) };
}
