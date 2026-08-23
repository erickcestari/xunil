//! A 16550 UART on COM1.
//!
//! The kernel's copy of the driver, separate from the bootloader's. They share
//! the chip's init sequence and nothing else: this one is locked, wired into the
//! shared console, and outlives the machine that set it up. The bootloader's is
//! a lock-free write-only stub. Unifying them would couple a driver with a
//! twenty-millisecond lifetime to one with the kernel's.

use core::fmt::{self, Write};

use crate::arch::x86_64::port::Port;

const COM1: u16 = 0x3f8;

const LSR_TRANSMIT_EMPTY: u8 = 1 << 5;

pub struct SerialPort {
    data: Port<u8>,
    interrupt_enable: Port<u8>,
    fifo_control: Port<u8>,
    line_control: Port<u8>,
    modem_control: Port<u8>,
    line_status: Port<u8>,
}

impl SerialPort {
    pub const fn new(base: u16) -> Self {
        Self {
            data: Port::new(base),
            interrupt_enable: Port::new(base + 1),
            fifo_control: Port::new(base + 2),
            line_control: Port::new(base + 3),
            modem_control: Port::new(base + 4),
            line_status: Port::new(base + 5),
        }
    }

    pub const fn com1() -> Self {
        Self::new(COM1)
    }

    /// Configure for 115200 8N1 and verify the chip answers in loopback.
    ///
    /// A `false` return means there is no UART at this address. Callers carry
    /// on: losing the log is worse than useless, refusing to boot over it is
    /// worse still.
    pub fn init(&mut self) -> bool {
        unsafe {
            self.interrupt_enable.write(0x00); // polled, no IRQs yet
            self.line_control.write(0x80); // DLAB: next two ports are the divisor
            self.data.write(0x01); // divisor low: 115200 baud
            self.interrupt_enable.write(0x00); // divisor high
            self.line_control.write(0x03); // 8 data bits, no parity, 1 stop bit
            self.fifo_control.write(0xc7); // enable and clear FIFOs, 14-byte trigger
            self.modem_control.write(0x0b); // DTR, RTS, OUT2

            // Loop transmit back to receive and check a byte survives the trip.
            self.modem_control.write(0x1e);
            self.data.write(0xae);
            let echoed = self.data.read();
            self.modem_control.write(0x0f); // normal operation
            echoed == 0xae
        }
    }

    pub fn write_byte(&mut self, byte: u8) {
        unsafe {
            while self.line_status.read() & LSR_TRANSMIT_EMPTY == 0 {
                core::hint::spin_loop();
            }
            self.data.write(byte);
        }
    }
}

impl Write for SerialPort {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            // Whatever is on the other end of the wire expects CRLF.
            if byte == b'\n' {
                self.write_byte(b'\r');
            }
            self.write_byte(byte);
        }
        Ok(())
    }
}
