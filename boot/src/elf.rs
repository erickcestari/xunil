//! A minimal ELF64 loader: just enough to place `PT_LOAD` segments.
//!
//! Deliberately not a general ELF parser. It handles exactly what our own
//! linker script emits — a static, non-relocatable, little-endian x86-64
//! executable — and rejects everything else loudly rather than guessing.

use crate::uefi::Status;
use crate::uefi::boot_services::BootServices;
use crate::uefi::memory::MemoryType;

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 0x3e;
const PT_LOAD: u32 = 1;

// Read permission is implied for every mapped segment, so there is no PF_R
// here: nothing would ever branch on it.
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;

/// Segments we can carry through to the page-table builder. Our kernel has
/// three (text, rodata, data+bss); the slack is for when it does not.
const MAX_SEGMENTS: usize = 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct Header {
    ident: [u8; 16],
    ty: u16,
    machine: u16,
    version: u32,
    entry: u64,
    phoff: u64,
    shoff: u64,
    flags: u32,
    ehsize: u16,
    phentsize: u16,
    phnum: u16,
    shentsize: u16,
    shnum: u16,
    shstrndx: u16,
}

const _: () = assert!(size_of::<Header>() == 64);

#[repr(C)]
#[derive(Clone, Copy)]
struct ProgramHeader {
    ty: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    paddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}

const _: () = assert!(size_of::<ProgramHeader>() == 56);

/// One loaded segment, described in the terms the page-table builder needs.
#[derive(Clone, Copy, Debug)]
pub struct Segment {
    pub virt_start: u64,
    pub virt_end: u64,
    pub flags: u32,
}

impl Segment {
    pub const fn writable(&self) -> bool {
        self.flags & PF_W != 0
    }

    pub const fn executable(&self) -> bool {
        self.flags & PF_X != 0
    }
}

#[derive(Debug)]
pub struct LoadedKernel {
    /// Physical base of the one contiguous block holding the whole image.
    pub phys_base: u64,
    /// Lowest page-aligned virtual address of the image.
    pub virt_base: u64,
    /// Size of the image span in bytes, page-aligned.
    pub size: u64,
    pub entry: u64,
    pub segments: [Segment; MAX_SEGMENTS],
    pub segment_count: usize,
}

// Variants carry context that is read through `Debug` on the failure path.
#[allow(dead_code)]
#[derive(Debug)]
pub enum ElfError {
    TooSmall,
    BadMagic,
    NotElf64,
    NotLittleEndian,
    NotExecutable(u16),
    WrongMachine(u16),
    NoLoadSegments,
    TooManySegments,
    /// Program headers point outside the file.
    Truncated,
    /// A segment's file contents exceed its memory size.
    BadSegment,
    Allocation(Status),
}

const PAGE_SIZE: u64 = 4096;

fn align_down(value: u64, align: u64) -> u64 {
    value & !(align - 1)
}

fn align_up(value: u64, align: u64) -> u64 {
    align_down(value + align - 1, align)
}

/// Read a `#[repr(C)]` struct out of a byte slice without assuming alignment.
///
/// The file buffer is page-aligned but nothing guarantees a program header
/// inside it is, so this must be an unaligned read.
fn read_at<T: Copy>(bytes: &[u8], offset: usize) -> Option<T> {
    if offset.checked_add(size_of::<T>())? > bytes.len() {
        return None;
    }
    Some(unsafe { core::ptr::read_unaligned(bytes.as_ptr().add(offset) as *const T) })
}

/// Parse `image` and copy its `PT_LOAD` segments into freshly allocated pages.
///
/// The whole image goes into a single contiguous physical block so the kernel's
/// virtual-to-physical mapping is one uniform offset, which is what makes
/// `kernel_phys_base` a meaningful thing to hand over.
pub fn load(
    bs: &BootServices,
    image: &[u8],
    memory_type: MemoryType,
) -> Result<LoadedKernel, ElfError> {
    let header: Header = read_at(image, 0).ok_or(ElfError::TooSmall)?;

    if header.ident[..4] != ELF_MAGIC {
        return Err(ElfError::BadMagic);
    }
    if header.ident[4] != ELFCLASS64 {
        return Err(ElfError::NotElf64);
    }
    if header.ident[5] != ELFDATA2LSB {
        return Err(ElfError::NotLittleEndian);
    }
    if header.ty != ET_EXEC {
        // A DYN image would need relocations applied; we link static on purpose
        // so that never comes up. Say so rather than loading something wrong.
        return Err(ElfError::NotExecutable(header.ty));
    }
    if header.machine != EM_X86_64 {
        return Err(ElfError::WrongMachine(header.machine));
    }

    // First pass: find the span the image occupies in virtual memory.
    let mut min_vaddr = u64::MAX;
    let mut max_vaddr = 0u64;
    let mut segments = [Segment {
        virt_start: 0,
        virt_end: 0,
        flags: 0,
    }; MAX_SEGMENTS];
    let mut segment_count = 0usize;

    for i in 0..header.phnum as usize {
        let offset = header.phoff as usize + i * header.phentsize as usize;
        let ph: ProgramHeader = read_at(image, offset).ok_or(ElfError::Truncated)?;
        if ph.ty != PT_LOAD || ph.memsz == 0 {
            continue;
        }
        if ph.filesz > ph.memsz {
            return Err(ElfError::BadSegment);
        }
        if segment_count == MAX_SEGMENTS {
            return Err(ElfError::TooManySegments);
        }

        min_vaddr = min_vaddr.min(align_down(ph.vaddr, PAGE_SIZE));
        max_vaddr = max_vaddr.max(align_up(ph.vaddr + ph.memsz, PAGE_SIZE));

        segments[segment_count] = Segment {
            virt_start: align_down(ph.vaddr, PAGE_SIZE),
            virt_end: align_up(ph.vaddr + ph.memsz, PAGE_SIZE),
            flags: ph.flags,
        };
        segment_count += 1;
    }

    if segment_count == 0 {
        return Err(ElfError::NoLoadSegments);
    }

    let size = max_vaddr - min_vaddr;
    let pages = (size / PAGE_SIZE) as usize;
    let phys_base = bs
        .allocate_pages(memory_type, pages)
        .map_err(ElfError::Allocation)?;

    // Zero first, so `.bss` and any inter-segment padding start clean.
    unsafe { core::ptr::write_bytes(phys_base as *mut u8, 0, size as usize) };

    // Second pass: copy file contents into place.
    for i in 0..header.phnum as usize {
        let offset = header.phoff as usize + i * header.phentsize as usize;
        let ph: ProgramHeader = read_at(image, offset).ok_or(ElfError::Truncated)?;
        if ph.ty != PT_LOAD || ph.memsz == 0 || ph.filesz == 0 {
            continue;
        }

        let src_start = ph.offset as usize;
        let src_end = src_start
            .checked_add(ph.filesz as usize)
            .ok_or(ElfError::Truncated)?;
        if src_end > image.len() {
            return Err(ElfError::Truncated);
        }

        let dest = phys_base + (ph.vaddr - min_vaddr);
        unsafe {
            core::ptr::copy_nonoverlapping(
                image.as_ptr().add(src_start),
                dest as *mut u8,
                ph.filesz as usize,
            );
        }
    }

    Ok(LoadedKernel {
        phys_base,
        virt_base: min_vaddr,
        size,
        entry: header.entry,
        segments,
        segment_count,
    })
}

impl LoadedKernel {
    pub fn segments(&self) -> &[Segment] {
        &self.segments[..self.segment_count]
    }
}
