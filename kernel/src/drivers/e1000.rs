//! The Intel 82540EM network card, which QEMU calls `e1000`.
//!
//! The card and the driver share two rings of descriptors, one to send and one
//! to receive. Each descriptor points at a buffer. The card reads and writes
//! them by itself (DMA), and sets a bit in each one it is done with.
//!
//! The card interrupts when frames arrive. The handler only takes note of it, and
//! whoever waits for frames reads them.
//!
//! Register names are from Intel's "PCI/PCI-X Family of Gigabit Ethernet
//! Controllers Software Developer's Manual".

use core::hint::spin_loop;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering, fence};
use core::time::Duration;

use xnuil_net::{Device, MAX_FRAME, TransmitError};

use crate::arch::x86_64::irq;
pub use crate::arch::x86_64::irq::Route;
use crate::drivers::pci;
use crate::memory::addr::PhysAddr;
use crate::memory::table::{Caching, Flags};
use crate::memory::{self, Frame, Page, VirtAddr};
use crate::sync::IrqSpinLock;
use crate::time;

const VENDOR_INTEL: u16 = 0x8086;
const DEVICE_82540EM: u16 = 0x100e;

const REGISTERS_LEN: u64 = 128 * 1024;

const CTRL: u32 = 0x0000;
const CTRL_AUTO_SPEED: u32 = 1 << 5;
const CTRL_LINK_UP: u32 = 1 << 6;
const CTRL_RESET: u32 = 1 << 26;

const STATUS: u32 = 0x0008;
const STATUS_LINK_UP: u32 = 1 << 1;

/// Why the card interrupts.
const ICR: u32 = 0x00c0;
/// Turns on the interrupts whose bits are set.
const IMS: u32 = 0x00d0;
/// The receive ring is full, or a frame arrived.
const INTERRUPT_CAUSES: u32 = 1 << 6 | 1 << 7;

/// Turns off the interrupts whose bits are set.
const IMC: u32 = 0x00d8;

const RCTL: u32 = 0x0100;
const RCTL_ENABLE: u32 = 1 << 1;
const RCTL_ACCEPT_BROADCAST: u32 = 1 << 15;
/// Leaves the frame check sequence out of the buffer.
const RCTL_STRIP_CRC: u32 = 1 << 26;

const TCTL: u32 = 0x0400;
const TCTL_ENABLE: u32 = 1 << 1;
const TCTL_PAD_SHORT: u32 = 1 << 3;
/// Collision settings the manual gives for full duplex.
const TCTL_COLLISION: u32 = 0x0f << 4 | 0x40 << 12;

/// The gap between frames, with the values the manual gives for this card.
const TIPG: u32 = 0x0410;
const TIPG_DEFAULT: u32 = 10 | 8 << 10 | 6 << 20;

/// The receive ring: address, length in bytes, and the two positions. The card
/// owns the descriptors from the head up to the tail.
const RDBAL: u32 = 0x2800;
const RDBAH: u32 = 0x2804;
const RDLEN: u32 = 0x2808;
const RDH: u32 = 0x2810;
const RDT: u32 = 0x2818;

/// The same for the send ring.
const TDBAL: u32 = 0x3800;
const TDBAH: u32 = 0x3804;
const TDLEN: u32 = 0x3808;
const TDH: u32 = 0x3810;
const TDT: u32 = 0x3818;

/// Which multicast addresses to accept, 128 registers.
const MTA: u32 = 0x5200;
const MTA_COUNT: u32 = 128;

/// Our MAC. The card loads it from its own memory when it resets.
const RAL0: u32 = 0x5400;
const RAH0: u32 = 0x5404;
const RAH_VALID: u32 = 1 << 31;

/// Must be a multiple of 8.
const RING_LEN: usize = 32;
/// What the card assumes unless told otherwise.
const BUFFER_LEN: u64 = 2048;

/// The card is done with this descriptor.
const DONE: u8 = 1 << 0;
/// The frame ends in this descriptor.
const RECEIVE_END: u8 = 1 << 1;

const SEND_END: u8 = 1 << 0;
const SEND_ADD_CRC: u8 = 1 << 1;
/// Set [`DONE`] once it is sent.
const SEND_REPORT: u8 = 1 << 3;

#[repr(C)]
#[derive(Clone, Copy)]
struct ReceiveDescriptor {
    buffer: u64,
    len: u16,
    checksum: u16,
    status: u8,
    errors: u8,
    special: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SendDescriptor {
    buffer: u64,
    len: u16,
    checksum_offset: u8,
    command: u8,
    status: u8,
    checksum_start: u8,
    special: u16,
}

const _: () = {
    assert!(size_of::<ReceiveDescriptor>() == 16);
    assert!(size_of::<SendDescriptor>() == 16);
    assert!(RING_LEN * 16 <= Frame::SIZE as usize);
};

#[derive(Clone, Copy, Debug)]
pub enum Error {
    NotFound,
    /// Its registers are not in memory, or not where the kernel can reach.
    NoRegisters,
    NoMemory,
    /// It did not come back from a reset.
    Stuck,
    /// It has no valid MAC.
    NoMac,
    /// No interrupt controller can carry its line.
    NoRoute,
}

static CARD: IrqSpinLock<Option<E1000>> = IrqSpinLock::new(None);
static IRQ: AtomicU8 = AtomicU8::new(0);
static ROUTE: irq::AtomicRoute = irq::AtomicRoute::none();
static FRAMES_WAITING: AtomicBool = AtomicBool::new(false);
pub static INTERRUPTS: AtomicU64 = AtomicU64::new(0);

/// Finds the card and starts it.
///
/// # Safety
/// Call once, with interrupts disabled, after the clock and the interrupt
/// controllers are set up.
pub unsafe fn init() -> Result<(), Error> {
    let function = pci::scan()
        .into_iter()
        .find(|function| (function.vendor, function.device_id) == (VENDOR_INTEL, DEVICE_82540EM))
        .ok_or(Error::NotFound)?;
    // SAFETY: nothing else drives this card, and the caller calls this once.
    let card = unsafe { E1000::start(&function)? };
    IRQ.store(function.irq(), Ordering::Relaxed);
    // SAFETY: the dispatcher asks `vector`, which answers from here on.
    ROUTE.store(unsafe { irq::open(function.irq()) }.map_err(|_| Error::NoRoute)?);
    card.registers.write(IMS, INTERRUPT_CAUSES);
    *CARD.lock() = Some(card);
    Ok(())
}

/// Runs `f` with the card, or returns `None` if there is none.
pub fn with<R>(f: impl FnOnce(&mut E1000) -> R) -> Option<R> {
    CARD.lock().as_mut().map(f)
}

/// The vector the card interrupts on, once it does.
pub fn vector() -> Option<usize> {
    (ROUTE.load() != Route::None).then(|| irq::vector(IRQ.load(Ordering::Relaxed)).into())
}

/// The IRQ of the card, and what carries it.
pub fn interrupt() -> (u8, Route) {
    (IRQ.load(Ordering::Relaxed), ROUTE.load())
}

/// Called from the card's arm of `trap::dispatch`.
///
/// # Safety
/// Only from that arm.
pub unsafe fn on_interrupt() {
    // Reading the cause also clears it, and the card lets go of the line. The
    // line can be shared, so the cause may be empty.
    let cause = with(|card| card.registers.read(ICR)).unwrap_or(0);
    if cause & INTERRUPT_CAUSES != 0 {
        INTERRUPTS.fetch_add(1, Ordering::Relaxed);
        FRAMES_WAITING.store(true, Ordering::Relaxed);
        crate::sched::wake_all();
    }
    let (irq, route) = interrupt();
    unsafe { irq::acknowledge(irq, route) };
}

/// Whether frames arrived since the last call. Read them all after a `true`:
/// the card does not interrupt again for the ones already there.
pub fn take_frames_waiting() -> bool {
    FRAMES_WAITING.swap(false, Ordering::Relaxed)
}

pub struct E1000 {
    registers: Registers,
    mac: [u8; 6],
    receive_ring: Ring<ReceiveDescriptor>,
    send_ring: Ring<SendDescriptor>,
}

impl E1000 {
    /// # Safety
    /// `function` must be an 82540EM that nothing else is using.
    unsafe fn start(function: &pci::Function) -> Result<Self, Error> {
        let address = function.memory_bar0().ok_or(Error::NoRegisters)?;
        let registers = Registers::map(address)?;
        function.enable_memory_and_dma();

        // The firmware may have left it running.
        registers.write(IMC, u32::MAX);
        registers.write(CTRL, registers.read(CTRL) | CTRL_RESET);
        // The time the card takes to load its MAC.
        wait(Duration::from_millis(5));
        if registers.read(CTRL) & CTRL_RESET != 0 {
            return Err(Error::Stuck);
        }
        registers.write(IMC, u32::MAX);
        registers.write(CTRL, registers.read(CTRL) | CTRL_LINK_UP | CTRL_AUTO_SPEED);

        let high = registers.read(RAH0);
        if high & RAH_VALID == 0 {
            return Err(Error::NoMac);
        }
        let [m0, m1, m2, m3] = registers.read(RAL0).to_le_bytes();
        let [m4, m5, _, _] = high.to_le_bytes();

        for index in 0..MTA_COUNT {
            registers.write(MTA + index * 4, 0);
        }

        let receive_ring = Ring::new(|buffer| ReceiveDescriptor {
            buffer,
            len: 0,
            checksum: 0,
            status: 0,
            errors: 0,
            special: 0,
        })?;
        registers.set_ring([RDBAL, RDBAH, RDLEN, RDH], receive_ring.address());
        // The card stops before the tail, so one descriptor is always unused.
        // With all of them the ring would look empty.
        registers.write(RDT, RING_LEN as u32 - 1);
        registers.write(RCTL, RCTL_ENABLE | RCTL_ACCEPT_BROADCAST | RCTL_STRIP_CRC);

        let send_ring = Ring::new(|buffer| SendDescriptor {
            buffer,
            len: 0,
            checksum_offset: 0,
            command: 0,
            // Nothing is being sent, so all of them are free.
            status: DONE,
            checksum_start: 0,
            special: 0,
        })?;
        registers.set_ring([TDBAL, TDBAH, TDLEN, TDH], send_ring.address());
        registers.write(TDT, 0);
        registers.write(TIPG, TIPG_DEFAULT);
        registers.write(TCTL, TCTL_ENABLE | TCTL_PAD_SHORT | TCTL_COLLISION);

        Ok(Self {
            registers,
            mac: [m0, m1, m2, m3, m4, m5],
            receive_ring,
            send_ring,
        })
    }

    pub fn is_link_up(&self) -> bool {
        self.registers.read(STATUS) & STATUS_LINK_UP != 0
    }
}

impl Device for E1000 {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), TransmitError> {
        if frame.len() > MAX_FRAME {
            return Err(TransmitError::TooLong);
        }
        let ring = &mut self.send_ring;
        let index = ring.next;
        // One descriptor stays unused here too, so this one is always free, and
        // the one after it tells whether we may use it.
        if ring.read(following(index)).status & DONE == 0 {
            return Err(TransmitError::Busy);
        }
        // SAFETY: the card is done with this buffer, and a frame fits in it.
        unsafe { ptr::copy_nonoverlapping(frame.as_ptr(), ring.buffer(index), frame.len()) };
        let descriptor = SendDescriptor {
            len: frame.len() as u16,
            command: SEND_END | SEND_ADD_CRC | SEND_REPORT,
            status: 0,
            ..ring.read(index)
        };
        ring.write(index, descriptor);
        ring.next = following(index);
        // The card must see the frame and the descriptor before the new tail.
        fence(Ordering::Release);
        self.registers.write(TDT, following(index) as u32);
        Ok(())
    }

    fn receive(&mut self, buf: &mut [u8; MAX_FRAME]) -> Option<usize> {
        // More than one only if the earlier ones are bad.
        for _ in 0..RING_LEN {
            let ring = &mut self.receive_ring;
            let index = ring.next;
            let descriptor = ring.read(index);
            if descriptor.status & DONE == 0 {
                return None;
            }
            // The frame must be read after the bit that says it is there.
            fence(Ordering::Acquire);

            let len = usize::from(descriptor.len);
            let is_good =
                descriptor.status & RECEIVE_END != 0 && descriptor.errors == 0 && len <= MAX_FRAME;
            if is_good {
                // SAFETY: the card is done with this buffer, and `len` fits in
                // both.
                unsafe { ptr::copy_nonoverlapping(ring.buffer(index), buf.as_mut_ptr(), len) };
            }

            // Give the descriptor back to the card.
            ring.write(
                index,
                ReceiveDescriptor {
                    status: 0,
                    ..descriptor
                },
            );
            ring.next = following(index);
            fence(Ordering::Release);
            self.registers.write(RDT, index as u32);
            if is_good {
                return Some(len);
            }
        }
        None
    }
}

const fn following(index: usize) -> usize {
    (index + 1) % RING_LEN
}

fn wait(duration: Duration) {
    // Not `time::sleep`, which needs the scheduler.
    let deadline = time::uptime() + duration;
    while time::uptime() < deadline {
        spin_loop();
    }
}

/// The card's registers, as mapped memory.
struct Registers {
    base: VirtAddr,
}

impl Registers {
    fn map(address: PhysAddr) -> Result<Self, Error> {
        let base = VirtAddr::from_phys(address);
        for index in 0..REGISTERS_LEN / Page::SIZE {
            let page = Page::containing(base).offset(index);
            // SAFETY: these are device registers that nothing has used yet, and
            // the page keeps its address.
            unsafe { memory::protect(page, Flags::WRITABLE, Caching::Uncached) }
                .map_err(|_| Error::NoRegisters)?;
        }
        Ok(Self { base })
    }

    fn pointer(&self, register: u32) -> *mut u32 {
        debug_assert!(
            u64::from(register) < REGISTERS_LEN && register.is_multiple_of(4),
            "no e1000 register at {register:#x}"
        );
        (self.base.as_u64() + u64::from(register)) as *mut u32
    }

    fn read(&self, register: u32) -> u32 {
        // SAFETY: `map` mapped all the registers.
        unsafe { ptr::read_volatile(self.pointer(register)) }
    }

    fn write(&self, register: u32, value: u32) {
        // SAFETY: as in `read`.
        unsafe { ptr::write_volatile(self.pointer(register), value) }
    }

    /// Tells the card where a ring is. The registers are the low and high half
    /// of its address, its length and its head.
    fn set_ring(&self, [low, high, len, head]: [u32; 4], address: PhysAddr) {
        self.write(low, address.as_u64() as u32);
        self.write(high, (address.as_u64() >> 32) as u32);
        self.write(len, RING_LEN as u32 * 16);
        self.write(head, 0);
    }
}

/// Descriptors of type `D`, and a buffer for each.
struct Ring<D> {
    descriptors: Frame,
    /// Each one has two buffers.
    buffers: [Frame; RING_LEN / 2],
    /// The descriptor to use next.
    next: usize,
    _descriptor: core::marker::PhantomData<D>,
}

impl<D: Copy> Ring<D> {
    /// `descriptor` makes one from the physical address of its buffer.
    fn new(descriptor: impl Fn(u64) -> D) -> Result<Self, Error> {
        let mut ring = Self {
            descriptors: memory::alloc().ok_or(Error::NoMemory)?,
            buffers: [Frame::from_index(0); RING_LEN / 2],
            next: 0,
            _descriptor: core::marker::PhantomData,
        };
        for frame in &mut ring.buffers {
            *frame = memory::alloc().ok_or(Error::NoMemory)?;
        }
        for index in 0..RING_LEN {
            ring.write(index, descriptor(ring.buffer_address(index).as_u64()));
        }
        Ok(ring)
    }

    const fn address(&self) -> PhysAddr {
        self.descriptors.start()
    }

    fn buffer_address(&self, index: usize) -> PhysAddr {
        let frame = self.buffers[index / 2].start().as_u64();
        PhysAddr::new(frame + (index % 2) as u64 * BUFFER_LEN)
    }

    fn buffer(&self, index: usize) -> *mut u8 {
        // SAFETY: the frame allocator only gives memory the direct map covers.
        unsafe { self.buffer_address(index).as_mut_ptr() }
    }

    fn pointer(&self, index: usize) -> *mut D {
        assert!(index < RING_LEN, "no descriptor {index} in the ring");
        // SAFETY: as in `buffer`, and the whole ring fits in its frame.
        unsafe { self.address().as_mut_ptr::<D>().add(index) }
    }

    fn read(&self, index: usize) -> D {
        // Volatile, because the card changes it.
        // SAFETY: `new` wrote every descriptor, and any bytes are a valid one.
        unsafe { ptr::read_volatile(self.pointer(index)) }
    }

    fn write(&mut self, index: usize, descriptor: D) {
        // SAFETY: the memory belongs to this ring.
        unsafe { ptr::write_volatile(self.pointer(index), descriptor) }
    }
}
