//! Reading the tables the firmware left in memory.
//!
//! The bootloader found the RSDP through a UEFI configuration table and handed
//! over its *physical* address -- the one field of the handoff that is not a
//! direct-map pointer, and the one `machine.rs` has been carrying since phase 4
//! for this. Everything below it is reached the same way: physical addresses in
//! the tables, read through the direct map.
//!
//! # Everything here is parsed out of bytes
//!
//! Not by casting to `#[repr(C)]` structs, which is the obvious approach and is
//! unsound here. An XSDT's entries start 36 bytes into the table and are eight
//! bytes each, so every one of them is 4-byte aligned and half are not 8-byte
//! aligned; reading one as a `u64` through a pointer is undefined, and with
//! `lto = true` it is the kind of undefined that turns into a widened move that
//! faults. MADT entries are worse: packed back to back with no padding at all.
//!
//! So the tables are `&[u8]` and every field goes through `from_le_bytes`. ACPI
//! is little-endian by definition, so that is also the correct thing rather
//! than merely the safe one.
//!
//! # Nothing here programs anything
//!
//! This module answers questions. `arch::x86_64::apic` acts on the answers.

use alloc::vec::Vec;

use crate::machine::Machine;
use crate::memory::VirtAddr;
use crate::memory::addr::PhysAddr;
use crate::sync::IrqSpinLock;

/// A table's four-character signature, kept as bytes so it can be compared and
/// printed without pretending it is UTF-8.
pub type Signature = [u8; 4];

pub const MADT: Signature = *b"APIC";
/// The Fixed ACPI Description Table. Signed `FACP`, not `FADT`.
pub const FADT: Signature = *b"FACP";

/// The header every table past the RSDP begins with.
const HEADER_LEN: usize = 36;

/// A local APIC, one per CPU the firmware describes.
#[derive(Clone, Copy, Debug)]
pub struct Cpu {
    pub acpi_id: u32,
    pub apic_id: u32,
    /// Whether the firmware says this processor can be started at all.
    pub enabled: bool,
    /// From a type 9 entry rather than a type 0. A machine with more than 255
    /// CPUs can only describe them this way, and a parser that ignores type 9
    /// concludes such a machine has no processors.
    pub x2apic: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct IoApic {
    pub id: u8,
    pub address: u32,
    /// The first global system interrupt this controller is responsible for.
    pub gsi_base: u32,
}

/// An IRQ that is not wired where you would assume.
///
/// IRQ0 is commonly remapped to GSI 2, which is the single most important
/// reason to read these rather than assume identity.
#[derive(Clone, Copy, Debug)]
pub struct SourceOverride {
    pub irq: u8,
    pub gsi: u32,
    pub flags: u16,
}

pub struct Madt {
    /// The 32-bit address from the header, or the 64-bit one from a type 5
    /// entry if the firmware supplied one. That override supersedes the header
    /// field, and QEMU never emits it -- so a parser that ignores it is right
    /// on every machine anyone tests on and wrong on the one that matters.
    pub local_apic: u64,
    /// Bit 0 of the MADT flags: the machine has the two 8259s wired up.
    pub pcat_compat: bool,
    pub cpus: Vec<Cpu>,
    pub io_apics: Vec<IoApic>,
    pub overrides: Vec<SourceOverride>,
}

/// What to write, and where, to turn the machine off.
#[derive(Clone, Copy, Debug)]
pub struct PowerOff {
    /// The port of the PM1a control register, and its value for "off".
    pub control: u16,
    pub sleep_type: u8,
    /// The same for PM1b, which few machines have.
    pub second: Option<(u16, u8)>,
    /// The port and value that put the chipset in ACPI mode.
    pub enable: Option<(u16, u8)>,
}

pub struct Tables {
    /// Every table signature reachable from the root, for the boot report.
    pub signatures: Vec<Signature>,
    /// ACPI revision from the RSDP: 0 means the 32-bit RSDT, 2+ the XSDT.
    pub revision: u8,
    pub madt: Option<Madt>,
    /// Whether the firmware says this machine has an 8042 keyboard controller.
    ///
    /// `None` is a real answer and the common one here: it means no FADT was
    /// reachable, or the one that was is too old to have the field. `just
    /// test-pit` boots with `acpi=off` and lands there every time.
    ///
    /// Three states rather than two because the difference matters at the other
    /// end. "The firmware says there is none" is a reason not to touch `0x64`;
    /// "nobody said" is not.
    pub eight_042: Option<bool>,
    pub power_off: Option<PowerOff>,
}

// Variants carry context that is read through `Debug` on the failure path, the
// same shape `MapError` and the bootloader's `PagingError` already use.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum Error {
    /// The firmware exposed no RSDP at all. The bootloader writes 0 for this.
    NoRsdp,
    BadSignature,
    BadChecksum(&'static str),
    /// A table claimed a length that cannot be right.
    BadLength(u32),
}

/// Read `len` bytes of physical memory through the direct map.
///
/// # Safety
/// `phys .. phys + len` must be inside the direct map, which covers everything
/// below `max_phys` -- floored at 4 GiB, so every table any firmware puts in
/// low memory qualifies.
unsafe fn bytes<'a>(phys: u64, len: usize) -> &'a [u8] {
    let virt = VirtAddr::from_phys(PhysAddr::new(phys));
    unsafe { core::slice::from_raw_parts(virt.as_u64() as *const u8, len) }
}

/// Do these bytes sum to zero, modulo 256?
///
/// Every ACPI table carries a byte chosen to make this true. It is weak
/// evidence of anything -- one byte of checksum over kilobytes of table -- but
/// it is strong evidence of the failure that actually happens, which is a
/// pointer that led somewhere that was never a table at all.
fn checksums(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte)) == 0
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

/// What `init` found, for everything downstream. Read many times, written once,
/// and never from an interrupt handler -- the tick needs the APIC's address,
/// not this.
static TABLES: IrqSpinLock<Option<Tables>> = IrqSpinLock::new(None);

/// Parse the tables and keep them.
///
/// # Safety
/// As [`parse`]. Call once, after the heap exists.
pub unsafe fn init(machine: &Machine) -> Result<(), Error> {
    let tables = unsafe { parse(machine) }?;
    *TABLES.lock() = Some(tables);
    Ok(())
}

/// Run `f` over the parsed tables, or `None` if there were none.
pub fn with<R>(f: impl FnOnce(&Tables) -> R) -> Option<R> {
    TABLES.lock().as_ref().map(f)
}

/// Whether the firmware says there is an 8042. See [`Tables::eight_042`].
pub fn eight_042_present() -> Option<bool> {
    with(|tables| tables.eight_042).flatten()
}

/// How to turn the machine off, if the firmware says.
pub fn power_off() -> Option<PowerOff> {
    with(|tables| tables.power_off).flatten()
}

/// The first I/O APIC the firmware described.
///
/// One is all this kernel programs. A machine with several splits the GSI space
/// between them and the second starts where the first leaves off; that is a
/// real configuration and this is not it, so `ioapic::init` reports the GSIs it
/// covers and refuses the ones it does not rather than guessing.
pub fn first_io_apic() -> Option<IoApic> {
    with(|tables| {
        tables
            .madt
            .as_ref()
            .and_then(|madt| madt.io_apics.first().copied())
    })
    .flatten()
}

/// What the firmware says about where `irq` is really wired, if anything.
pub fn source_override(irq: u8) -> Option<SourceOverride> {
    with(|tables| {
        tables
            .madt
            .as_ref()
            .and_then(|madt| madt.overrides.iter().find(|over| over.irq == irq).copied())
    })
    .flatten()
}

/// Where the local APIC's registers are, according to the firmware.
pub fn local_apic_address() -> Option<u64> {
    with(|tables| tables.madt.as_ref().map(|madt| madt.local_apic)).flatten()
}

/// Walk the tables and copy out what the kernel cares about.
///
/// # Safety
/// `machine.rsdp_addr` must be what the firmware reported, and the direct map
/// must be live.
pub unsafe fn parse(machine: &Machine) -> Result<Tables, Error> {
    if machine.rsdp_addr == 0 {
        return Err(Error::NoRsdp);
    }

    // The RSDP is 20 bytes at revision 0 and 36 at revision 2, with a second
    // checksum covering the longer form. Read the short one first: its length
    // field is inside the part the first checksum covers.
    let short = unsafe { bytes(machine.rsdp_addr, 20) };
    if &short[..8] != b"RSD PTR " {
        return Err(Error::BadSignature);
    }
    if !checksums(short) {
        return Err(Error::BadChecksum("rsdp"));
    }

    let revision = short[15];
    let (root_phys, entry_width) = if revision >= 2 {
        let long = unsafe { bytes(machine.rsdp_addr, 36) };
        if !checksums(long) {
            return Err(Error::BadChecksum("rsdp 2.0"));
        }
        (u64_at(long, 24), 8)
    } else {
        (u32_at(short, 16) as u64, 4)
    };

    let root = unsafe { table(root_phys) }?;
    let entries = (root.len() - HEADER_LEN) / entry_width;

    let mut signatures = Vec::new();
    let mut madt = None;
    let mut eight_042 = None;
    let mut power_off = None;
    for index in 0..entries {
        let offset = HEADER_LEN + index * entry_width;
        let phys = if entry_width == 8 {
            u64_at(root, offset)
        } else {
            u32_at(root, offset) as u64
        };

        // One bad pointer should cost one table, not the whole walk.
        let Ok(sdt) = (unsafe { table(phys) }) else {
            continue;
        };
        let signature: Signature = sdt[..4].try_into().unwrap();
        signatures.push(signature);
        if signature == MADT {
            madt = Some(parse_madt(sdt));
        }
        if signature == FADT {
            eight_042 = parse_boot_architecture(sdt);
            power_off = unsafe { parse_power_off(sdt) };
        }
    }

    Ok(Tables {
        signatures,
        revision,
        madt,
        eight_042,
        power_off,
    })
}

/// Read one table: its header first, for the length, then the whole thing.
///
/// # Safety
/// As [`bytes`].
unsafe fn table<'a>(phys: u64) -> Result<&'a [u8], Error> {
    let header = unsafe { bytes(phys, HEADER_LEN) };
    let length = u32_at(header, 4);
    // A table shorter than its own header is not a table, and one claiming
    // sixteen megabytes is a pointer that landed in something else.
    if (length as usize) < HEADER_LEN || length > 16 * 1024 * 1024 {
        return Err(Error::BadLength(length));
    }

    let full = unsafe { bytes(phys, length as usize) };
    if !checksums(full) {
        return Err(Error::BadChecksum("sdt"));
    }
    Ok(full)
}

/// The FADT's `IAPC_BOOT_ARCH` word, or `None` if this FADT cannot have one.
///
/// Two guards, and they are not the same guard. The field was added in ACPI
/// 2.0, so a revision below 3 does not have it -- and the bytes at offset 109
/// in a revision-1 FADT are not reserved, they are the tail of `DAY_ALRM`,
/// `MON_ALRM` and `CENTURY`. Reading them and calling the result a flags word
/// is how a machine with an 8042 gets told it has none.
///
/// The length check is separate because a table can be truncated at any
/// revision, and `u16_at` past the end would panic rather than answer.
fn parse_boot_architecture(sdt: &[u8]) -> Option<bool> {
    const REVISION: usize = 8;
    const IAPC_BOOT_ARCH: usize = 109;
    /// Bit 1: "8042 present". Bit 0 is "legacy devices", which is a broader
    /// claim about ISA in general and not the question being asked.
    const HAS_8042: u16 = 1 << 1;

    if sdt[REVISION] < 3 || sdt.len() < IAPC_BOOT_ARCH + 2 {
        return None;
    }
    Some(u16_at(sdt, IAPC_BOOT_ARCH) & HAS_8042 != 0)
}

/// # Safety
/// As [`table`], for the DSDT this FADT points at.
unsafe fn parse_power_off(fadt: &[u8]) -> Option<PowerOff> {
    const DSDT: usize = 40;
    const SMI_COMMAND: usize = 48;
    const ACPI_ENABLE: usize = 52;
    const PM1A_CONTROL: usize = 64;
    const PM1B_CONTROL: usize = 68;

    if fadt.len() < PM1B_CONTROL + 4 {
        return None;
    }
    // Zero means that the machine does not have it.
    let port = |offset| {
        u16::try_from(u32_at(fadt, offset))
            .ok()
            .filter(|&port| port != 0)
    };
    let dsdt = unsafe { table(u32_at(fadt, DSDT).into()) }.ok()?;
    let (sleep_type, second_type) = find_sleep_type(&dsdt[HEADER_LEN..])?;
    Some(PowerOff {
        control: port(PM1A_CONTROL)?,
        sleep_type,
        second: port(PM1B_CONTROL).map(|port| (port, second_type)),
        enable: port(SMI_COMMAND).map(|port| (port, fadt[ACPI_ENABLE])),
    })
}

/// The values for PM1a and PM1b in `_S5_`, the state in which the machine is
/// off.
///
/// The DSDT is bytecode and this does not run it. It looks for the bytes that
/// define `_S5_`, which compilers always write the same way: a name, then a
/// package of small numbers.
pub fn find_sleep_type(aml: &[u8]) -> Option<(u8, u8)> {
    const NAME: &[u8] = b"\x08_S5_\x12";
    const NAME_FROM_ROOT: &[u8] = b"\x08\\_S5_\x12";

    let package = [NAME, NAME_FROM_ROOT].into_iter().find_map(|name| {
        let start = aml.windows(name.len()).position(|bytes| bytes == name)?;
        aml.get(start + name.len()..)
    })?;
    // The top two bits say how many more bytes the length has. After it comes
    // the number of elements.
    let extra = usize::from(package.first()? >> 6);
    let elements = package.get(1 + extra + 1..)?;
    let (first, rest) = small_number(elements)?;
    let (second, _) = small_number(rest)?;
    Some((first, second))
}

/// Reads one number in bytecode, and returns what follows it. A sleep type has
/// three bits, so anything larger is not one.
fn small_number(aml: &[u8]) -> Option<(u8, &[u8])> {
    const BYTE: u8 = 0x0a;
    let (value, rest) = match aml {
        [BYTE, value, rest @ ..] => (*value, rest),
        // 0 and 1 have opcodes of their own.
        [value @ (0 | 1), rest @ ..] => (*value, rest),
        _ => return None,
    };
    (value < 8).then_some((value, rest))
}

fn parse_madt(sdt: &[u8]) -> Madt {
    let mut madt = Madt {
        local_apic: u32_at(sdt, 36) as u64,
        pcat_compat: u32_at(sdt, 40) & 1 != 0,
        cpus: Vec::new(),
        io_apics: Vec::new(),
        overrides: Vec::new(),
    };

    let mut offset = 44;
    while offset + 2 <= sdt.len() {
        let kind = sdt[offset];
        let length = sdt[offset + 1] as usize;
        // A zero length would never advance. Firmware that emits one has
        // already lost, but an infinite loop here is a hang with no output
        // rather than a table that stops early.
        if length < 2 || offset + length > sdt.len() {
            break;
        }
        let entry = &sdt[offset..offset + length];

        match kind {
            0 if length >= 8 => madt.cpus.push(Cpu {
                acpi_id: entry[2] as u32,
                apic_id: entry[3] as u32,
                enabled: u32_at(entry, 4) & 1 != 0,
                x2apic: false,
            }),
            1 if length >= 12 => madt.io_apics.push(IoApic {
                id: entry[2],
                address: u32_at(entry, 4),
                gsi_base: u32_at(entry, 8),
            }),
            2 if length >= 10 => madt.overrides.push(SourceOverride {
                irq: entry[3],
                gsi: u32_at(entry, 4),
                flags: u16_at(entry, 8),
            }),
            // Local APIC address override. Supersedes the header field.
            5 if length >= 12 => madt.local_apic = u64_at(entry, 4),
            // Processor local x2APIC: how a machine with more than 255 CPUs
            // describes them.
            9 if length >= 16 => madt.cpus.push(Cpu {
                acpi_id: u32_at(entry, 12),
                apic_id: u32_at(entry, 4),
                enabled: u32_at(entry, 8) & 1 != 0,
                x2apic: true,
            }),
            _ => {}
        }

        offset += length;
    }

    madt
}
