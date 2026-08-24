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

// ---------------------------------------------------------------------------
// Receive.
//
// Everything above is the console's write side, owned by `Console` behind its
// lock. None of it is reachable from an interrupt handler, and it should not be:
// a handler that took the console lock to read a byte would be taking the lock
// the interrupted code may be holding.
//
// So the receive path has its own port constants and its own ring, in the shape
// `drivers::ps2` established -- read the device, put it somewhere, wake,
// acknowledge -- with one difference that matters. The 8042 holds one byte and
// the rule there is to read exactly once. A 16550 has a sixteen-byte FIFO and
// raises one interrupt for the lot, so the rule here is to read until the status
// register says there is nothing left. Reading once leaves up to fifteen
// characters stuck until somebody types a sixteenth, which looks like dropped
// input rather than like a bug in a handler.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use crate::arch::x86_64::{apic, ioapic, pic};
use crate::sync::IrqSpinLock;

use super::ps2::Ring;

const DATA: Port<u8> = Port::new(COM1);
const INTERRUPT_ENABLE: Port<u8> = Port::new(COM1 + 1);
/// Only the loopback injection touches this, and only under test. Normal
/// operation leaves the modem-control register exactly as `init` set it, with
/// OUT2 already gating the interrupt pin onto IRQ4.
#[cfg(feature = "selftest")]
const MODEM_CONTROL: Port<u8> = Port::new(COM1 + 4);
const LINE_STATUS: Port<u8> = Port::new(COM1 + 5);

/// Status bit 0: there is a byte waiting to be read.
const LSR_DATA_READY: u8 = 1 << 0;
/// Interrupt-enable bit 0: raise one when a byte arrives.
const IER_RECEIVE: u8 = 1 << 0;

/// Where IRQ4 arrives, whichever controller delivers it.
pub const SERIAL_VECTOR: u8 = pic::MASTER_BASE + 4;
const SERIAL_IRQ: u8 = 4;

/// How COM1 reaches the CPU, which decides how to acknowledge it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    None,
    IoApic,
    Pic,
}

impl Route {
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::IoApic => "i/o apic",
            Self::Pic => "8259 irq4",
        }
    }
}

static ROUTE: AtomicU8 = AtomicU8::new(0);
pub static BYTES: AtomicU64 = AtomicU64::new(0);
pub static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Bytes from the wire, waiting for the decoder task.
///
/// Larger than the keyboard's sixteen because a terminal sends a whole escape
/// sequence in one go and a paste arrives as fast as the line can carry it --
/// neither of which a person's fingers can do.
static BYTE_RING: IrqSpinLock<Ring<64>> = IrqSpinLock::new(Ring::new());

pub fn take_byte() -> Option<u8> {
    BYTE_RING.lock().pop()
}

pub fn pending() -> usize {
    BYTE_RING.lock().len()
}

pub fn route() -> Route {
    match ROUTE.load(Ordering::Relaxed) {
        1 => Route::IoApic,
        2 => Route::Pic,
        _ => Route::None,
    }
}

/// Called from the IRQ4 arm of `trap::dispatch`.
///
/// # Safety
/// Only from that arm.
pub unsafe fn on_interrupt() {
    // Until the FIFO is empty. See the note at the top of this section: one
    // interrupt can mean sixteen bytes.
    while unsafe { LINE_STATUS.read() } & LSR_DATA_READY != 0 {
        let byte = unsafe { DATA.read() };
        BYTES.fetch_add(1, Ordering::Relaxed);
        if !BYTE_RING.lock().push(byte) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }

    crate::sched::wake_all();
    unsafe { acknowledge() };
}

/// # Safety
/// From the handler only.
unsafe fn acknowledge() {
    match route() {
        Route::IoApic => unsafe { apic::end_of_interrupt() },
        Route::Pic => unsafe { pic::end_of_interrupt(SERIAL_IRQ) },
        Route::None => {}
    }
}

// Variants carry context that is read through `Debug` on the failure path.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum Error {
    /// COM1 did not answer its loopback probe at boot, so there is no UART.
    NotPresent,
    /// Neither an I/O APIC nor the 8259 could carry IRQ4.
    NoRoute,
}

/// Start delivering received bytes.
///
/// # Safety
/// Call once, with interrupts disabled, after whichever controller is going to
/// carry this is itself initialised.
pub unsafe fn init_receive(present: bool) -> Result<(), Error> {
    if !present {
        return Err(Error::NotPresent);
    }

    unsafe {
        // Drain whatever the firmware left, so the first interrupt is about a
        // byte somebody sent to us rather than one already sitting there.
        while LINE_STATUS.read() & LSR_DATA_READY != 0 {
            let _ = DATA.read();
        }

        route_irq()?;

        // Last. The line is now routed and dispatched, so a byte arriving
        // between this write and the next instruction lands somewhere that
        // handles it.
        INTERRUPT_ENABLE.write(IER_RECEIVE);
    }
    Ok(())
}

/// # Safety
/// `SERIAL_VECTOR` must already be a vector `trap::dispatch` handles.
unsafe fn route_irq() -> Result<(), Error> {
    if ioapic::is_present() {
        let route = ioapic::route_for_irq(SERIAL_IRQ, SERIAL_VECTOR);
        if unsafe { ioapic::program(route, apic::id() as u8) }.is_ok() {
            ROUTE.store(1, Ordering::Relaxed);
            return Ok(());
        }
    }

    if !apic::is_enabled() {
        unsafe { pic::unmask(SERIAL_IRQ) };
        ROUTE.store(2, Ordering::Relaxed);
        return Ok(());
    }

    Err(Error::NoRoute)
}

/// Put a byte into the receiver as though the wire had carried it.
///
/// The serial analogue of `ps2::inject`, and the same problem: `just test` runs
/// with stdin from `/dev/null`, so a test cannot type. The UART's own loopback
/// mode is what makes it possible -- `MCR` bit 4 wires the transmitter to the
/// receiver, which is the same trick `init` already uses to find out whether
/// there is a chip there at all.
///
/// # Safety
/// The receive path must be initialised. Delivers a real IRQ4.
#[cfg(feature = "selftest")]
pub unsafe fn inject(byte: u8) {
    unsafe {
        let saved = MODEM_CONTROL.read();
        // DTR, RTS, OUT1, OUT2 and LOOP. OUT2 has to stay set: it is the gate
        // between the chip's interrupt pin and IRQ4, and dropping it here would
        // make the injected byte arrive with no interrupt to announce it.
        MODEM_CONTROL.write(saved | 0x10);
        DATA.write(byte);
        // The byte is in the receiver now; the handler reads it. Restore first
        // so that a real byte arriving next is not looped back to us.
        MODEM_CONTROL.write(saved);
    }
}
