//! Reading ELF64 executables, for both sides of the handoff.
//!
//! Deliberately not a general ELF parser. It handles exactly what this
//! project's own linker scripts emit -- a static, non-relocatable,
//! little-endian x86-64 executable -- and rejects everything else loudly rather
//! than guessing.
//!
//! # Why this is a crate rather than a module
//!
//! The bootloader has loaded the kernel this way since phase 0, and phase 7
//! needs the kernel to load a ring-3 program the same way. The kernel does not
//! and must not link against the bootloader, so the part they share moved here.
//!
//! What they share is *parsing*: validating the header and describing the
//! `PT_LOAD` segments. What they do not share is *placement*, and that
//! distinction is the whole reason this file has no `load` function. The
//! bootloader puts every segment in one contiguous physical block, because the
//! handoff wants a single physical-to-virtual offset it can describe in one
//! field. The kernel wants nothing of the sort: it maps scattered frames into
//! contiguous *virtual* addresses, which is what its own allocator gives it.
//! Those were never the same code and folding them together would mean
//! inventing a physical-contiguity requirement the kernel does not have.

#![no_std]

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

/// Segments a caller can carry through to a page-table builder. Our binaries
/// have three (text, rodata, data+bss); the slack is for when they do not.
pub const MAX_SEGMENTS: usize = 8;

pub const PAGE_SIZE: u64 = 4096;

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

/// One `PT_LOAD` segment, described in the terms a page-table builder needs.
#[derive(Clone, Copy, Debug)]
pub struct Segment {
    /// Page-aligned, rounded outward, so a caller can map whole pages.
    pub virt_start: u64,
    pub virt_end: u64,
    /// Where the bytes are in the file, and how many there are. The rest of the
    /// segment is `.bss` and has to be zeroed rather than copied.
    pub file_offset: u64,
    pub file_size: u64,
    /// Where the bytes go inside the segment, which is not `virt_start`: that
    /// was rounded down to a page boundary and this was not.
    pub virt_addr: u64,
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

/// A parsed image: where it wants to live, where it starts, and what to place.
#[derive(Debug)]
pub struct Image {
    /// Lowest page-aligned virtual address the image occupies.
    pub virt_base: u64,
    /// Size of the span in bytes, page-aligned.
    pub size: u64,
    pub entry: u64,
    segments: [Segment; MAX_SEGMENTS],
    segment_count: usize,
}

impl Image {
    pub fn segments(&self) -> &[Segment] {
        &self.segments[..self.segment_count]
    }
}

// Variants carry context that is read through `Debug` on the failure path.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum Error {
    TooSmall,
    BadMagic,
    NotElf64,
    NotLittleEndian,
    /// A `DYN` image would need relocations applied; everything here links
    /// static on purpose, so this is a build that went wrong rather than an
    /// image to try harder with.
    NotExecutable(u16),
    WrongMachine(u16),
    NoLoadSegments,
    TooManySegments,
    /// Program headers point outside the file.
    Truncated,
    /// A segment's file contents exceed its memory size.
    BadSegment,
}

pub const fn align_down(value: u64, align: u64) -> u64 {
    value & !(align - 1)
}

pub const fn align_up(value: u64, align: u64) -> u64 {
    align_down(value + align - 1, align)
}

/// Read a `#[repr(C)]` struct out of a byte slice without assuming alignment.
///
/// The file buffer may be page-aligned but nothing guarantees a program header
/// inside it is, so this must be an unaligned read.
fn read_at<T: Copy>(bytes: &[u8], offset: usize) -> Option<T> {
    if offset.checked_add(size_of::<T>())? > bytes.len() {
        return None;
    }
    Some(unsafe { core::ptr::read_unaligned(bytes.as_ptr().add(offset) as *const T) })
}

/// Validate `image` and describe its loadable segments. Copies nothing.
pub fn parse(image: &[u8]) -> Result<Image, Error> {
    let header: Header = read_at(image, 0).ok_or(Error::TooSmall)?;

    if header.ident[..4] != ELF_MAGIC {
        return Err(Error::BadMagic);
    }
    if header.ident[4] != ELFCLASS64 {
        return Err(Error::NotElf64);
    }
    if header.ident[5] != ELFDATA2LSB {
        return Err(Error::NotLittleEndian);
    }
    if header.ty != ET_EXEC {
        return Err(Error::NotExecutable(header.ty));
    }
    if header.machine != EM_X86_64 {
        return Err(Error::WrongMachine(header.machine));
    }

    let mut min_vaddr = u64::MAX;
    let mut max_vaddr = 0u64;
    let mut segments = [Segment {
        virt_start: 0,
        virt_end: 0,
        file_offset: 0,
        file_size: 0,
        virt_addr: 0,
        flags: 0,
    }; MAX_SEGMENTS];
    let mut segment_count = 0usize;

    for index in 0..header.phnum as usize {
        let offset = header.phoff as usize + index * header.phentsize as usize;
        let ph: ProgramHeader = read_at(image, offset).ok_or(Error::Truncated)?;
        if ph.ty != PT_LOAD || ph.memsz == 0 {
            continue;
        }
        if ph.filesz > ph.memsz {
            return Err(Error::BadSegment);
        }
        if segment_count == MAX_SEGMENTS {
            return Err(Error::TooManySegments);
        }

        // The file range has to be inside the file. Checked here, once, so no
        // caller has to remember to before it copies.
        let end = (ph.offset as usize)
            .checked_add(ph.filesz as usize)
            .ok_or(Error::Truncated)?;
        if end > image.len() {
            return Err(Error::Truncated);
        }

        min_vaddr = min_vaddr.min(align_down(ph.vaddr, PAGE_SIZE));
        max_vaddr = max_vaddr.max(align_up(ph.vaddr + ph.memsz, PAGE_SIZE));

        segments[segment_count] = Segment {
            virt_start: align_down(ph.vaddr, PAGE_SIZE),
            virt_end: align_up(ph.vaddr + ph.memsz, PAGE_SIZE),
            file_offset: ph.offset,
            file_size: ph.filesz,
            virt_addr: ph.vaddr,
            flags: ph.flags,
        };
        segment_count += 1;
    }

    if segment_count == 0 {
        return Err(Error::NoLoadSegments);
    }

    Ok(Image {
        virt_base: min_vaddr,
        size: max_vaddr - min_vaddr,
        entry: header.entry,
        segments,
        segment_count,
    })
}
