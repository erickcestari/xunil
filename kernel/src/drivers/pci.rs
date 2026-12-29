//! Finds the devices on the PCI bus.
//!
//! Each device has 256 bytes of configuration space that say what it is. They
//! are read through two ports: one takes the address, the other has the data.
//! PCI Express also maps them in memory, but the ports still work there.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::arch::x86_64::port::Port;
use crate::memory::addr::PhysAddr;
use crate::sync::IrqSpinLock;

/// The address and data ports. Locked together, or an interrupt between the
/// two accesses could change the address.
static CONFIG: IrqSpinLock<(Port<u32>, Port<u32>)> =
    IrqSpinLock::new((Port::new(0xcf8), Port::new(0xcfc)));

const ENABLE: u32 = 1 << 31;

const REG_ID: u8 = 0x00;
const REG_COMMAND: u8 = 0x04;
const REG_CLASS: u8 = 0x08;
const REG_HEADER: u8 = 0x0c;
/// Not in a bridge. The next register has the high half if it is 64 bits.
const REG_BAR0: u8 = 0x10;
/// Only in a bridge.
const REG_BUSES: u8 = 0x18;

/// The low byte is the interrupt line.
const REG_INTERRUPT: u8 = 0x3c;

const COMMAND_MEMORY: u32 = 1 << 1;
/// Lets the device read and write memory by itself.
const COMMAND_BUS_MASTER: u32 = 1 << 2;

const BAR_IS_PORT: u32 = 1 << 0;
const BAR_TYPE: u32 = 0b11 << 1;
const BAR_TYPE_64_BIT: u32 = 0b10 << 1;

/// What reads give when there is no device.
const NO_VENDOR: u16 = 0xffff;

const HEADER_BRIDGE: u8 = 1;
const HEADER_MULTIFUNCTION: u8 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl fmt::Display for Address {
    /// The way `lspci` writes it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.bus, self.device, self.function)
    }
}

/// One function of a device. Most devices have only one.
#[derive(Clone, Copy, Debug)]
pub struct Function {
    pub address: Address,
    pub vendor: u16,
    pub device_id: u16,
    pub class: u8,
    pub subclass: u8,
}

impl Function {
    pub const fn class_name(&self) -> &'static str {
        match (self.class, self.subclass) {
            (0x01, 0x06) => "sata controller",
            (0x01, _) => "storage",
            (0x02, 0x00) => "ethernet controller",
            (0x02, _) => "network",
            (0x03, _) => "display",
            (0x06, 0x00) => "host bridge",
            (0x06, 0x01) => "isa bridge",
            (0x06, 0x04) => "pci bridge",
            (0x06, _) => "bridge",
            (0x0c, 0x03) => "usb controller",
            (0x0c, 0x05) => "smbus",
            _ => "other",
        }
    }

    /// Where the firmware put the device's first block of registers. `None` if
    /// it is not in memory.
    pub fn memory_bar0(&self) -> Option<PhysAddr> {
        let low = read(self.address, REG_BAR0);
        if low & BAR_IS_PORT != 0 {
            return None;
        }
        let high = if low & BAR_TYPE == BAR_TYPE_64_BIT {
            read(self.address, REG_BAR0 + 4)
        } else {
            0
        };
        let address = u64::from(high) << 32 | u64::from(low & !0xf);
        (address != 0).then_some(PhysAddr::new(address))
    }

    /// The IRQ the firmware gave the device. It is right for the 8259, and for
    /// the I/O APIC in QEMU. A real machine may use another input there, which
    /// only the ACPI bytecode tells.
    pub fn irq(&self) -> u8 {
        read(self.address, REG_INTERRUPT) as u8
    }

    /// Lets the CPU reach the device's registers, and the device reach memory.
    pub fn enable_memory_and_dma(&self) {
        // The high half is the status, where writing a 0 changes nothing.
        let command = read(self.address, REG_COMMAND) & 0xffff;
        write(
            self.address,
            REG_COMMAND,
            command | COMMAND_MEMORY | COMMAND_BUS_MASTER,
        );
    }
}

/// Every function on bus 0 and on the buses behind its bridges.
pub fn scan() -> Vec<Function> {
    let mut functions = Vec::new();
    let mut buses = vec![0];
    while let Some(bus) = buses.pop() {
        for device in 0..32 {
            for number in 0..8 {
                let address = Address {
                    bus,
                    device,
                    function: number,
                };
                let header = (read(address, REG_HEADER) >> 16) as u8;
                if let Some(function) = identify(address) {
                    functions.push(function);
                    if header & !HEADER_MULTIFUNCTION == HEADER_BRIDGE {
                        let behind = (read(address, REG_BUSES) >> 8) as u8;
                        // Buses are numbered away from the CPU. Anything else is
                        // a bridge nobody set up, and could make this loop.
                        if behind > bus {
                            buses.push(behind);
                        }
                    }
                }
                // A device with one function may answer for all eight. One with
                // no function 0 is not there, and reads all ones.
                if number == 0 && (header == 0xff || header & HEADER_MULTIFUNCTION == 0) {
                    break;
                }
            }
        }
    }
    functions
}

fn identify(address: Address) -> Option<Function> {
    let id = read(address, REG_ID);
    let vendor = id as u16;
    if vendor == NO_VENDOR {
        return None;
    }
    let class = read(address, REG_CLASS);
    Some(Function {
        address,
        vendor,
        device_id: (id >> 16) as u16,
        class: (class >> 24) as u8,
        subclass: (class >> 16) as u8,
    })
}

/// Reads the 32-bit register at `offset`, which must be a multiple of 4.
fn read(address: Address, offset: u8) -> u32 {
    let ports = CONFIG.lock();
    // SAFETY: the lock keeps the two accesses together, and reading these
    // registers changes nothing in the device.
    unsafe {
        ports.0.write(selector(address, offset));
        ports.1.read()
    }
}

fn write(address: Address, offset: u8, value: u32) {
    let ports = CONFIG.lock();
    // SAFETY: the lock keeps the two accesses together. What the value does to
    // the device is up to the functions above.
    unsafe {
        ports.0.write(selector(address, offset));
        ports.1.write(value);
    }
}

fn selector(address: Address, offset: u8) -> u32 {
    debug_assert!(
        offset.is_multiple_of(4),
        "unaligned pci register {offset:#x}"
    );
    ENABLE
        | u32::from(address.bus) << 16
        | u32::from(address.device) << 11
        | u32::from(address.function) << 8
        | u32::from(offset)
}
