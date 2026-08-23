//! The interrupt descriptor table.
//!
//! 256 gates, all of them filled. Vectors above the 32 architectural exceptions
//! have no meaning yet, but a table with holes turns a stray interrupt into a
//! triple fault, and "unexpected interrupt 200" is a far better thing to read
//! than a silent reboot.

use crate::sync::Global;

use super::cpu::{self, DescriptorTablePointer};
use super::gdt;
use super::trap;

pub const ENTRIES: usize = 256;

/// Present, DPL 0, 64-bit interrupt gate.
///
/// The alternative encoding, `0x8f`, is a *trap* gate, which differs in one
/// respect: an interrupt gate clears `IF` on entry and a trap gate does not.
/// `IF` is already clear everywhere today, but once phase 5 turns interrupts on,
/// a trap gate means handlers can be interrupted by the very device they are
/// servicing. Defaulting to the one that cannot surprise us costs nothing.
const INTERRUPT_GATE: u8 = 0x8e;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Entry {
    offset_low: u16,
    selector: u16,
    /// Bits 0..3 select an interrupt stack table slot; 0 means "keep the
    /// current stack". The rest of the byte is reserved.
    ist: u8,
    flags: u8,
    offset_mid: u16,
    offset_high: u32,
    _reserved: u32,
}

const _: () = assert!(size_of::<Entry>() == 16);

impl Entry {
    const EMPTY: Self = Self {
        offset_low: 0,
        selector: 0,
        ist: 0,
        flags: 0,
        offset_mid: 0,
        offset_high: 0,
        _reserved: 0,
    };

    fn set(&mut self, handler: unsafe extern "C" fn(), ist: u8) {
        let address = handler as usize as u64;
        *self = Self {
            offset_low: address as u16,
            selector: gdt::KERNEL_CODE,
            ist: ist & 0x7,
            flags: INTERRUPT_GATE,
            offset_mid: (address >> 16) as u16,
            offset_high: (address >> 32) as u32,
            _reserved: 0,
        };
    }
}

static IDT: Global<[Entry; ENTRIES]> = Global::new([Entry::EMPTY; ENTRIES]);

/// Point every vector at its stub and load the table.
///
/// # Safety
/// Call once, after [`super::gdt::init`], with interrupts disabled.
pub unsafe fn init() {
    unsafe {
        let idt = IDT.get_mut();
        for (vector, entry) in idt.iter_mut().enumerate() {
            entry.set(trap::STUBS[vector], ist_for(vector));
        }

        let pointer = DescriptorTablePointer::new(idt.as_ptr() as u64, size_of_val(idt));
        cpu::lidt(&pointer);
    }
}

/// Which exceptions get a private stack.
///
/// Only the ones that can fire when the current stack is already unusable. `#DF`
/// is the important one: it is what a stack overflow becomes once the page fault
/// for the guard page cannot be delivered.
const fn ist_for(vector: usize) -> u8 {
    match vector {
        trap::DOUBLE_FAULT => gdt::IST_DOUBLE_FAULT,
        trap::NMI => gdt::IST_NMI,
        _ => 0,
    }
}
