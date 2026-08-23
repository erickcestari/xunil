//! Leaving UEFI behind: memory-map translation, `ExitBootServices`, and the
//! jump into the kernel.
//!
//! Everything in here is ordered around one hard rule: **after
//! `ExitBootServices` returns, there is no allocator and no firmware call left**.
//! Every buffer the kernel will receive has to exist before that point, which is
//! why the sizes are computed up front and the conversion below is pure
//! arithmetic over memory we already own.

use xnuil_boot_info::{MemoryKind, MemoryRegion};

use crate::uefi::boot_services::BootServices;
use crate::uefi::memory::{MemoryMap, MemoryType};
use crate::uefi::{Handle, Status};

/// Memory types we define ourselves so our own allocations are identifiable in
/// the memory map after the firmware is gone. UEFI reserves `0x8000_0000` and up
/// for exactly this.
pub const MT_KERNEL_IMAGE: MemoryType = MemoryType::custom(0);
pub const MT_KERNEL_STACK: MemoryType = MemoryType::custom(1);
pub const MT_PAGE_TABLES: MemoryType = MemoryType::custom(2);
pub const MT_BOOT_INFO: MemoryType = MemoryType::custom(3);
pub const MT_INITRD: MemoryType = MemoryType::custom(4);

/// `ExitBootServices` can legitimately fail once if the map key went stale
/// between fetching the map and the call. More than a couple of rounds means
/// something else is wrong and looping forever would just hang silently.
const MAX_EXIT_ATTEMPTS: usize = 8;

/// A physical range the framebuffer occupies, so it can be labelled rather than
/// handed to the frame allocator as if it were RAM.
#[derive(Clone, Copy, Default)]
pub struct FramebufferRange {
    pub start: u64,
    pub end: u64,
}

impl FramebufferRange {
    fn contains(&self, addr: u64) -> bool {
        self.start != self.end && addr >= self.start && addr < self.end
    }
}

fn classify(ty: MemoryType, start: u64, fb: FramebufferRange) -> MemoryKind {
    if fb.contains(start) {
        return MemoryKind::Framebuffer;
    }
    match ty {
        MemoryType::CONVENTIONAL => MemoryKind::Usable,
        // The firmware's own code and data, plus our image and pool. All of it
        // becomes free once the kernel is off the bootloader's page tables.
        MemoryType::LOADER_CODE
        | MemoryType::LOADER_DATA
        | MemoryType::BOOT_SERVICES_CODE
        | MemoryType::BOOT_SERVICES_DATA => MemoryKind::Bootloader,
        MemoryType::RUNTIME_SERVICES_CODE | MemoryType::RUNTIME_SERVICES_DATA => {
            MemoryKind::UefiRuntime
        }
        MemoryType::ACPI_RECLAIM => MemoryKind::AcpiReclaimable,
        MemoryType::ACPI_NVS => MemoryKind::AcpiNvs,
        MemoryType::UNUSABLE => MemoryKind::BadMemory,
        MT_KERNEL_IMAGE | MT_KERNEL_STACK => MemoryKind::KernelAndStack,
        MT_PAGE_TABLES => MemoryKind::PageTables,
        // Deliberately not `Bootloader`: the kernel reclaims that once it is off
        // the bootloader's page tables, and the `BootInfo` it is still reading
        // lives in here.
        MT_BOOT_INFO => MemoryKind::BootInfo,
        // Not `Bootloader`, for the same reason `MT_BOOT_INFO` is not: the
        // kernel reads these bytes long after `reclaim` runs, and releasing a
        // frame does not zero it -- so the mistake would look like it worked.
        MT_INITRD => MemoryKind::Initrd,
        _ => MemoryKind::Reserved,
    }
}

/// Translate the firmware's memory map into the kernel's vocabulary.
///
/// Sorts by address and coalesces adjacent runs of the same kind, so the kernel
/// sees a tidy map instead of the fragmented one UEFI hands out. Returns how
/// many regions were written.
pub fn build_regions(map: &MemoryMap, out: &mut [MemoryRegion], fb: FramebufferRange) -> usize {
    let mut count = 0usize;

    for desc in unsafe { map.iter() } {
        if count == out.len() {
            break;
        }
        if desc.page_count == 0 {
            continue;
        }
        out[count] = MemoryRegion {
            start: desc.physical_start,
            end: desc.end(),
            kind: classify(desc.ty, desc.physical_start, fb),
        };
        count += 1;
    }

    // The spec does not promise a sorted map. Insertion sort: n is on the order
    // of a hundred and this runs once.
    for i in 1..count {
        let mut j = i;
        while j > 0 && out[j - 1].start > out[j].start {
            out.swap(j - 1, j);
            j -= 1;
        }
    }

    // Coalesce touching regions of the same kind.
    let mut write = 0usize;
    for read in 1..count {
        if out[write].end == out[read].start && out[write].kind == out[read].kind {
            out[write].end = out[read].end;
        } else {
            write += 1;
            out[write] = out[read];
        }
    }

    if count == 0 { 0 } else { write + 1 }
}

/// Highest physical address the identity and direct maps need to span.
///
/// Deliberately *not* the maximum over every descriptor. QEMU with OVMF reports
/// a reserved window running to 1 TiB, and spanning it with 2 MiB pages costs
/// 8 MiB of page tables to map address space nothing will ever touch.
///
/// So the span is: everything the kernel might actually address -- real memory
/// of any flavour, plus the framebuffer explicitly -- and nothing that is
/// reserved or MMIO. Floored at 4 GiB, which covers every legacy range the
/// kernel wants early (local APIC, I/O APIC, PCI configuration space, flash)
/// for ten pages of tables. Anything past that is the kernel's to map once it
/// owns its own page tables in a later phase.
pub fn highest_address(map: &MemoryMap, fb: FramebufferRange) -> u64 {
    const FLOOR: u64 = 4 * 1024 * 1024 * 1024;

    let mut max = fb.end.max(FLOOR);
    for desc in unsafe { map.iter() } {
        if matches!(
            desc.ty,
            MemoryType::RESERVED | MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE
        ) {
            continue;
        }
        max = max.max(desc.end());
    }
    max
}

/// Fetch the memory map and leave UEFI, retrying if the key goes stale.
///
/// The retry is not defensive padding: `ExitBootServices` compares the key
/// against the current map, and anything at all that perturbs the map between
/// the two calls invalidates it. On failure the specification requires fetching
/// the map again before trying once more, which is what this does.
pub fn exit_boot_services(
    bs: &BootServices,
    image: Handle,
    buffer: &mut [u8],
) -> Result<MemoryMap, Status> {
    let mut last = Status::INVALID_PARAMETER;
    for _ in 0..MAX_EXIT_ATTEMPTS {
        let map = match bs.get_memory_map(buffer) {
            Ok(map) => map,
            Err((status, _)) => return Err(status),
        };
        let status = (bs.exit_boot_services)(image, map.key);
        if status.is_success() {
            return Ok(map);
        }
        last = status;
    }
    Err(last)
}

/// Switch to our page tables and enter the kernel. Never returns.
///
/// The ordering inside the `asm!` block is load-bearing:
///
/// - `mov cr3` is safe only because the new tables identity-map the memory this
///   very instruction stream lives in. Drop that identity map and the next
///   instruction fetch triple-faults.
/// - `rsp` is only switched afterwards, so the firmware stack we are still on
///   has to be identity-mapped too. It is.
/// - The pushed zero stands in for a return address, which puts `rsp` in the
///   state a `call` would have left it and gives a stack walk a place to stop.
///
/// # Safety
/// `cr3` must be a valid PML4 that maps this code, `stack_top` and `entry`, and
/// `boot_info` must be an address valid in that same mapping.
pub unsafe fn enter_kernel(cr3: u64, stack_top: u64, entry: u64, boot_info: u64) -> ! {
    unsafe {
        core::arch::asm!(
            "mov cr3, {cr3}",
            "mov rsp, {stack}",
            "xor rbp, rbp",
            "push 0",
            "jmp {entry}",
            cr3 = in(reg) cr3,
            stack = in(reg) stack_top,
            entry = in(reg) entry,
            in("rdi") boot_info,
            options(noreturn),
        )
    }
}
