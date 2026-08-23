//! The 8042 keyboard controller, and IRQ1.
//!
//! Two ports. `0x60` is data in both directions; `0x64` is the status register
//! when read and the command register when written. Everything else about this
//! device is which byte means what and how long you are allowed to wait.
//!
//! # What the handler does, and what it does not
//!
//! Read the byte, put it in a ring, wake anything waiting, acknowledge. No
//! decoding, no printing, no allocation. An interrupt runs on whichever task's
//! stack it landed on, with `IF` clear, so the budget is a couple of hundred
//! bytes and the whole time is time no other interrupt is being delivered --
//! including the timer, which is what preemption is built on.
//!
//! The ring drops rather than blocks when it is full. A handler that waited for
//! room would be waiting for a task that cannot run until the handler returns,
//! which on one CPU is a machine that stops. Dropping is counted, and the count
//! is on the boot report, because a dropped scancode and a decoder that lost a
//! key look identical from the console.
//!
//! # Two routes, one vector
//!
//! `pic::MASTER_BASE` is `0x20`, so IRQ1 through the 8259 arrives on `0x21` by
//! construction. The I/O APIC is told the same number, so there is one vector,
//! one dispatch arm, and a handler that does not know which controller
//! delivered it. What differs is the acknowledgement, and that is decided by
//! [`route`] rather than by the vector -- the same shape `time::on_tick` uses
//! for a timer that may be either the local APIC's or the 8254.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use crate::acpi;
use crate::arch::x86_64::port::Port;
use crate::arch::x86_64::{apic, ioapic, pic};
use crate::sync::IrqSpinLock;

const DATA: Port<u8> = Port::new(0x60);
const STATUS: Port<u8> = Port::new(0x64);
const COMMAND: Port<u8> = Port::new(0x64);

/// Status bit 0: there is a byte in the output buffer for us to read.
const OUTPUT_FULL: u8 = 1 << 0;
/// Status bit 1: the input buffer still holds a byte the controller has not
/// taken, so writing another would overwrite it.
const INPUT_FULL: u8 = 1 << 1;

const CMD_READ_CONFIG: u8 = 0x20;
const CMD_WRITE_CONFIG: u8 = 0x60;
const CMD_DISABLE_PORT2: u8 = 0xa7;
const CMD_DISABLE_PORT1: u8 = 0xad;
const CMD_ENABLE_PORT1: u8 = 0xae;
const CMD_SELF_TEST: u8 = 0xaa;
const CMD_TEST_PORT1: u8 = 0xab;
/// Write the next byte into the output buffer as though the keyboard had sent
/// it, IRQ and all. See [`inject`].
#[cfg(feature = "selftest")]
const CMD_WRITE_OUTPUT: u8 = 0xd2;

const SELF_TEST_PASSED: u8 = 0x55;
const PORT1_TEST_PASSED: u8 = 0x00;

/// Config bit 0: raise IRQ1 when the keyboard has sent something.
const CONFIG_PORT1_INTERRUPT: u8 = 1 << 0;
/// Config bit 4: *disable* the first port's clock. Cleared to enable.
const CONFIG_PORT1_CLOCK_OFF: u8 = 1 << 4;
/// Config bit 6: have the controller translate set 2 into set 1.
const CONFIG_TRANSLATE: u8 = 1 << 6;

/// The vector IRQ1 arrives on, whichever controller delivers it.
pub const KEYBOARD_VECTOR: u8 = pic::MASTER_BASE + 1;
const KEYBOARD_IRQ: u8 = 1;

/// How the keyboard reaches the CPU, which decides how to acknowledge it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    /// Nothing is routed; there is no keyboard.
    None,
    /// A redirection entry in the I/O APIC, acknowledged to the local APIC.
    IoApic,
    /// IRQ1 unmasked on the 8259, acknowledged to the 8259.
    Pic,
}

impl Route {
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::IoApic => "i/o apic",
            Self::Pic => "8259 irq1",
        }
    }
}

static ROUTE: AtomicU8 = AtomicU8::new(0);
/// Scancodes the handler has seen, and ones it had nowhere to put.
pub static SCANCODES: AtomicU64 = AtomicU64::new(0);
pub static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Raw bytes from the controller, waiting for the decoder task.
///
/// Sixteen is generous for a human: the decoder runs on the next scheduling
/// round, which at 1 kHz is a millisecond, and nobody types sixteen keys in
/// one. It is not generous for a stuck decoder, which is the point -- the drop
/// counter starts moving instead of memory growing.
static SCANCODE_RING: IrqSpinLock<Ring<16>> = IrqSpinLock::new(Ring::new());

/// A fixed-size byte queue that drops the newest when full.
///
/// Dropping the newest rather than the oldest, which is the opposite of what a
/// log wants and the right way round for input: the keys already queued are the
/// ones somebody typed first, and losing them to make room for later ones
/// reorders what they meant.
pub struct Ring<const N: usize> {
    slots: [u8; N],
    head: usize,
    len: usize,
}

impl<const N: usize> Ring<N> {
    pub const fn new() -> Self {
        Self {
            slots: [0; N],
            head: 0,
            len: 0,
        }
    }

    /// Returns whether there was room.
    pub fn push(&mut self, value: u8) -> bool {
        if self.len == N {
            return false;
        }
        self.slots[(self.head + self.len) % N] = value;
        self.len += 1;
        true
    }

    pub fn pop(&mut self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }
        let value = self.slots[self.head];
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some(value)
    }

    pub const fn len(&self) -> usize {
        self.len
    }
}

/// Take the oldest scancode, if there is one. Never blocks.
pub fn take_scancode() -> Option<u8> {
    SCANCODE_RING.lock().pop()
}

/// How many scancodes are waiting to be decoded.
pub fn pending() -> usize {
    SCANCODE_RING.lock().len()
}

pub fn route() -> Route {
    match ROUTE.load(Ordering::Relaxed) {
        1 => Route::IoApic,
        2 => Route::Pic,
        _ => Route::None,
    }
}

/// Called from the IRQ1 arm of `trap::dispatch`.
///
/// # Safety
/// Only from that arm, and only for an interrupt the controller really
/// delivered -- the acknowledgement at the end retires whatever is in service.
pub unsafe fn on_interrupt() {
    // Unconditionally, and before the status register is consulted. A handler
    // that reads the status first and returns early when it says "nothing here"
    // leaves the byte in the buffer on any controller that disagrees, and the
    // controller then never raises IRQ1 again because its buffer is still full.
    let scancode = unsafe { DATA.read() };

    SCANCODES.fetch_add(1, Ordering::Relaxed);
    if !SCANCODE_RING.lock().push(scancode) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }

    // After the push and before the acknowledgement. Waking first would let a
    // decoder that is somehow already running find an empty ring, and waking
    // after the EOI would open a window in which the next interrupt is
    // deliverable while this one has not been accounted for.
    crate::sched::wake_all();

    unsafe { acknowledge() };
}

/// # Safety
/// From the handler only.
unsafe fn acknowledge() {
    match route() {
        Route::IoApic => unsafe { apic::end_of_interrupt() },
        Route::Pic => unsafe { pic::end_of_interrupt(KEYBOARD_IRQ) },
        Route::None => {}
    }
}

// Variants carry context that is read through `Debug` on the failure path.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum Error {
    /// The FADT says this machine has no 8042. Nothing was touched.
    NotPresent,
    /// The controller never took a command, or never answered one.
    Unresponsive,
    /// The controller failed its own self-test. `0x55` is the pass.
    SelfTest(u8),
    /// The keyboard port failed its test. `0x00` is the pass.
    PortTest(u8),
    /// Neither an I/O APIC nor the 8259 could carry IRQ1.
    NoRoute,
}

/// Bring the controller up and route IRQ1.
///
/// # Safety
/// Call once, with interrupts disabled, after the ACPI tables are parsed and
/// after whichever interrupt controller is going to carry this is itself
/// initialised.
pub unsafe fn init() -> Result<(), Error> {
    // The FADT's answer gates *probing*, not believing. Absent means do not
    // touch `0x64` at all -- on a machine without an 8042 those ports may be
    // something else, and poking them is how a laptop hangs at boot. Present or
    // unstated means go ahead and let the controller's own self-test decide,
    // because a device that answers is better evidence than a firmware flag.
    if acpi::eight_042_present() == Some(false) {
        return Err(Error::NotPresent);
    }

    unsafe {
        // Both ports off first, so nothing arrives mid-configuration and ends
        // up half-interpreted.
        command(CMD_DISABLE_PORT1)?;
        command(CMD_DISABLE_PORT2)?;

        // Whatever the firmware's own driver left behind. Discarded rather than
        // decoded: it is the tail of somebody else's conversation.
        drain();

        let mut config = command_with_answer(CMD_READ_CONFIG)?;
        // Translation on, so the controller turns set 2 into set 1 and the
        // decoder has one encoding to know. The alternative is asking the
        // keyboard to switch sets with a command real hardware is entitled to
        // ignore -- and a keyboard that ignores it answers in set 2 while the
        // decoder reads set 1, which is not a failure, it is wrong letters.
        //
        // Set here rather than inherited, because "whatever the firmware left"
        // is not an encoding.
        config |= CONFIG_TRANSLATE | CONFIG_PORT1_INTERRUPT;
        config &= !CONFIG_PORT1_CLOCK_OFF;
        command_with_argument(CMD_WRITE_CONFIG, config)?;

        match command_with_answer(CMD_SELF_TEST)? {
            SELF_TEST_PASSED => {}
            other => return Err(Error::SelfTest(other)),
        }

        // The self-test resets some controllers back to their power-on config,
        // so the write above is repeated rather than trusted. Cheap, and the
        // failure it prevents is a keyboard that works until the next reboot on
        // different hardware.
        command_with_argument(CMD_WRITE_CONFIG, config)?;

        match command_with_answer(CMD_TEST_PORT1)? {
            PORT1_TEST_PASSED => {}
            other => return Err(Error::PortTest(other)),
        }

        command(CMD_ENABLE_PORT1)?;
        drain();

        route_irq()?;
    }
    Ok(())
}

/// Pick a controller for IRQ1 and open it.
///
/// # Safety
/// `KEYBOARD_VECTOR` must already be a vector `trap::dispatch` handles.
unsafe fn route_irq() -> Result<(), Error> {
    if ioapic::is_present() {
        let route = ioapic::route_for_irq(KEYBOARD_IRQ, KEYBOARD_VECTOR);
        if unsafe { ioapic::program(route, apic::id() as u8) }.is_ok() {
            ROUTE.store(1, Ordering::Relaxed);
            return Ok(());
        }
    }

    // No I/O APIC means no MADT, which means the local APIC was never enabled
    // and the 8259 still reaches the CPU directly. That is the `acpi=off` path,
    // and it is a different route rather than a worse one.
    if !apic::is_enabled() {
        unsafe { pic::unmask(KEYBOARD_IRQ) };
        ROUTE.store(2, Ordering::Relaxed);
        return Ok(());
    }

    // The local APIC is on and there is no I/O APIC to program. `apic::init`
    // masked LINT0, so the 8259 has no wire to the CPU any more and unmasking
    // it would produce a keyboard that silently never interrupts.
    Err(Error::NoRoute)
}

/// Push a byte into the controller's output buffer as though the keyboard sent
/// it.
///
/// How the self-tests press keys. There is no way to do it from outside: `just
/// test` runs with `-display none` and stdin from `/dev/null`, and there is no
/// QMP socket to send a `send-key` through -- deliberately, because `timeout`
/// plus `-serial stdio` on an interactive terminal gets QEMU SIGTTOU'd before it
/// executes an instruction. So the keys are pressed from in here, and what they
/// exercise is the real controller, the real interrupt and the real decoder
/// rather than a synthetic push into the ring.
///
/// Behind the test feature because a kernel that can forge its own input is a
/// kernel with a keylogger's worth of machinery in it for no reason.
///
/// # Safety
/// The controller must be initialised. Delivers a real IRQ1.
#[cfg(feature = "selftest")]
pub unsafe fn inject(scancode: u8) -> Result<(), Error> {
    unsafe { command_with_argument(CMD_WRITE_OUTPUT, scancode) }
}

/// Spin until the controller will accept a write, then send `value` to `0x60`.
///
/// Bounded, because every wait on this device is bounded: a controller that is
/// not there never clears the busy bit, and an unbounded spin at boot is a hang
/// with nothing on screen.
unsafe fn send_data(value: u8) -> Result<(), Error> {
    wait_for_input_empty()?;
    unsafe { DATA.write(value) };
    Ok(())
}

unsafe fn command(byte: u8) -> Result<(), Error> {
    wait_for_input_empty()?;
    unsafe { COMMAND.write(byte) };
    Ok(())
}

unsafe fn command_with_argument(byte: u8, argument: u8) -> Result<(), Error> {
    unsafe {
        command(byte)?;
        send_data(argument)
    }
}

unsafe fn command_with_answer(byte: u8) -> Result<u8, Error> {
    unsafe {
        command(byte)?;
        read_answer()
    }
}

/// How many times to look before giving up on the controller.
///
/// Not a duration: there is no clock yet on some of the paths that reach here,
/// and a spin count is honest about being a spin count. Large enough that a
/// working controller under TCG is never mistaken for a missing one.
const ATTEMPTS: u32 = 100_000;

fn wait_for_input_empty() -> Result<(), Error> {
    for _ in 0..ATTEMPTS {
        if unsafe { STATUS.read() } & INPUT_FULL == 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(Error::Unresponsive)
}

unsafe fn read_answer() -> Result<u8, Error> {
    for _ in 0..ATTEMPTS {
        if unsafe { STATUS.read() } & OUTPUT_FULL != 0 {
            return Ok(unsafe { DATA.read() });
        }
        core::hint::spin_loop();
    }
    Err(Error::Unresponsive)
}

/// Throw away whatever is already in the output buffer.
unsafe fn drain() {
    for _ in 0..16 {
        if unsafe { STATUS.read() } & OUTPUT_FULL == 0 {
            return;
        }
        let _ = unsafe { DATA.read() };
    }
}
