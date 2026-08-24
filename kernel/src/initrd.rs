//! The initramfs: ustar, parsed where it lies.
//!
//! `docs/ROADMAP.md` asks the bootloader to "pass an initramfs in `BootInfo`
//! rather than inventing a second way to get bytes into the kernel", and phase 7
//! already carried one file across those two fields. This is the same two fields
//! with an archive behind them.
//!
//! # Why an archive rather than a list of files
//!
//! The bootloader could read N files and pass N pointers. It should not, and the
//! reason is in `boot/src/handoff.rs`: `build_regions` coalesces adjacent
//! regions of the same kind, so several `MT_INITRD` allocations that happen to
//! abut merge into one and the memory map stops being able to say where one file
//! ends and the next begins.
//!
//! # Why ustar
//!
//! It is the simplest archive format that is a real format: fixed 512-byte
//! headers, sizes in octal ASCII, no compression, no central directory, and
//! `tar cf` on any machine produces it. The parser below is about sixty lines
//! and there is nothing in it to get subtly wrong -- which matters, because
//! these are the first bytes the kernel parses that were not produced by its own
//! linker.
//!
//! Everything is borrowed from the archive rather than copied out. The region is
//! `MemoryKind::Initrd`, which `reclaim` never touches, so a `&'static [u8]`
//! into it stays valid for the life of the boot.

/// Every field in a ustar header is at a fixed offset in a 512-byte block.
const BLOCK: usize = 512;
const NAME: usize = 0;
const NAME_LEN: usize = 100;
const SIZE: usize = 124;
const SIZE_LEN: usize = 12;
const MAGIC: usize = 257;
/// GNU tar writes `ustar  \0`; POSIX writes `ustar\000`. Only the first five
/// bytes are common to both, so only those are checked.
const MAGIC_LEN: usize = 5;
const TYPE: usize = 156;
/// A plain file is `0`, and older archives write NUL for the same thing.
const TYPE_FILE: u8 = b'0';
const TYPE_FILE_OLD: u8 = 0;

/// One member of the archive.
#[derive(Clone, Copy)]
pub struct Entry<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

/// Walk the members in order.
///
/// Stops at the first thing that is not a header, which covers the two ways an
/// archive ends: the pair of zero blocks `tar` writes, and running out of bytes.
/// Both are "no more entries" rather than errors -- a truncated archive is
/// indistinguishable from a finished one at this level, and the entries that
/// were read are still good.
pub fn entries(archive: &[u8]) -> impl Iterator<Item = Entry<'_>> {
    let mut offset = 0;
    core::iter::from_fn(move || {
        loop {
            let header = archive.get(offset..offset + BLOCK)?;

            // The end-of-archive marker, and also what a zero-filled tail looks
            // like. Either way there is nothing more to find.
            if header[MAGIC..MAGIC + MAGIC_LEN] != *b"ustar" {
                return None;
            }

            let size = octal(&header[SIZE..SIZE + SIZE_LEN])?;
            let data_start = offset + BLOCK;
            // Entries are padded out to a whole number of blocks.
            let data_end = data_start.checked_add(size)?;
            let next = data_start.checked_add(size.next_multiple_of(BLOCK))?;

            let data = archive.get(data_start..data_end)?;
            offset = next;

            // Directories, symlinks and the long-name extensions are skipped
            // rather than refused: an archive built by somebody else's `tar` may
            // well have them, and none of them is a program to run.
            let kind = header[TYPE];
            if kind != TYPE_FILE && kind != TYPE_FILE_OLD {
                continue;
            }

            let name = name(&header[NAME..NAME + NAME_LEN])?;
            return Some(Entry { name, data });
        }
    })
}

/// The bytes of one member, by name.
pub fn find<'a>(archive: &'a [u8], wanted: &str) -> Option<&'a [u8]> {
    entries(archive)
        .find(|entry| entry.name == wanted)
        .map(|entry| entry.data)
}

/// Whether this looks like an archive at all, for the boot report.
pub fn is_archive(bytes: &[u8]) -> bool {
    matches!(bytes.get(MAGIC..MAGIC + MAGIC_LEN), Some(b"ustar"))
}

/// A NUL-padded name field.
///
/// Not NUL-*terminated*: a name that fills all hundred bytes has no terminator,
/// which is the case a `CStr`-shaped parser gets wrong by reading into the next
/// field.
fn name(field: &[u8]) -> Option<&str> {
    let end = field
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(field.len());
    core::str::from_utf8(&field[..end]).ok()
}

/// An octal ASCII field, space- or NUL-padded at either end.
///
/// Checked rather than wrapping. A size field is attacker-controlled the moment
/// the archive comes from anywhere but our own justfile, and a wrapped size is a
/// slice that reads past the end of the buffer.
fn octal(field: &[u8]) -> Option<usize> {
    let mut value: usize = 0;
    let mut seen = false;
    for &byte in field {
        match byte {
            b'0'..=b'7' => {
                value = value.checked_mul(8)?.checked_add((byte - b'0') as usize)?;
                seen = true;
            }
            b' ' | 0 => {
                // Padding. Trailing padding ends the number; leading padding is
                // skipped, which is why this does not break out.
                if seen {
                    break;
                }
            }
            _ => return None,
        }
    }
    seen.then_some(value)
}
