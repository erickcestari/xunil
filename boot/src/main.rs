//! xnuil's UEFI bootloader.
//!
//! Reads `\xnuil\kernel.elf` off the volume it was itself loaded from, places
//! its segments in physical memory, builds a fresh set of page tables, leaves
//! UEFI, and enters the kernel in the higher half with a [`BootInfo`] in `rdi`.
//!
//! Everything the firmware offers is gone the moment `ExitBootServices` returns,
//! so the serial port comes up on the third line and stays the source of truth
//! for the rest of the boot.

#![no_std]
#![no_main]

mod elf;
mod handoff;
mod paging;
mod serial;
mod uefi;

use xnuil_boot_info::{
    BOOT_MAGIC, BOOT_VERSION, BootInfo, FramebufferInfo, KERNEL_VIRTUAL_BASE, MemoryRegion,
    PHYSICAL_MEMORY_OFFSET,
};

use handoff::{
    FramebufferRange, MT_BOOT_INFO, MT_INITRD, MT_KERNEL_IMAGE, MT_KERNEL_STACK, MT_PAGE_TABLES,
};
use paging::{LARGE_PAGE_SIZE, NO_CACHE, NO_EXECUTE, PAGE_SIZE, PRESENT, PageTables, WRITABLE};
use uefi::boot_services::BootServices;
use uefi::file::{File, LOADED_IMAGE_GUID, LoadedImage, SIMPLE_FILE_SYSTEM_GUID, SimpleFileSystem};
use uefi::gop::{GOP_GUID, GraphicsOutput};
use uefi::memory::MemoryType;
use uefi::system::SystemTable;
use uefi::{Handle, Status, ascii_to_ucs2};

/// Where the kernel lives on the ESP. Matches what the justfile stages.
const KERNEL_PATH: &str = "\\xnuil\\kernel.elf";
/// The initramfs, a ustar archive the justfile packs. Phase 7 read one ELF
/// here; the path is the only thing that changed, because `read_file` never
/// cared what the bytes were.
const INITRD_PATH: &str = "\\xnuil\\initrd.tar";

/// Stack the kernel is entered on. It sits directly below the kernel image in
/// virtual memory, with an unmapped guard page beneath it, so a stack overflow
/// page-faults instead of quietly chewing through whatever is next.
const KERNEL_STACK_SIZE: u64 = 64 * 1024;
const KERNEL_STACK_TOP: u64 = KERNEL_VIRTUAL_BASE;
const KERNEL_STACK_BOTTOM: u64 = KERNEL_STACK_TOP - KERNEL_STACK_SIZE;

/// Preferred graphics mode. If the firmware has not got it, whatever mode it is
/// already in is used instead.
const PREFERRED_WIDTH: u32 = 1024;
const PREFERRED_HEIGHT: u32 = 768;

/// Headroom on the memory-map buffer and region array. Every allocation we make
/// can split a free region and add a descriptor to the map we are about to read,
/// so both need to be sized for a map slightly larger than the one we measured.
const REGION_SLACK: usize = 16;

// Variants carry context that is read through `Debug` by `efi_main`.
#[allow(dead_code)]
#[derive(Debug)]
enum BootError {
    Firmware(Status),
    Elf(elf::ElfError),
    Paging(paging::PagingError),
    NoGraphicsOutput,
    /// The firmware reported a pixel format with no usable linear framebuffer.
    UnusableFramebuffer,
    ShortRead {
        expected: u64,
        actual: usize,
    },
    /// There is no kernel on the ESP. Fatal, unlike a missing init.
    MissingKernel,
}

impl From<Status> for BootError {
    fn from(status: Status) -> Self {
        Self::Firmware(status)
    }
}

impl From<elf::ElfError> for BootError {
    fn from(error: elf::ElfError) -> Self {
        Self::Elf(error)
    }
}

impl From<paging::PagingError> for BootError {
    fn from(error: paging::PagingError) -> Self {
        Self::Paging(error)
    }
}

#[unsafe(no_mangle)]
extern "efiapi" fn efi_main(image: Handle, system_table: *mut SystemTable) -> Status {
    match boot(image, system_table) {
        // `boot` only returns on failure; the success path diverges into the
        // kernel and never comes back here.
        Ok(()) => Status::LOAD_ERROR,
        Err(error) => {
            println!("[boot] FAILED: {error:?}");
            Status::LOAD_ERROR
        }
    }
}

fn boot(image: Handle, system_table: *mut SystemTable) -> Result<(), BootError> {
    let st = unsafe { &*system_table };
    let bs = unsafe { st.boot_services() };

    // The firmware resets the machine after five minutes of an application not
    // finishing. Debugging at a gdb breakpoint takes longer than that.
    let _ = bs.disable_watchdog();

    let serial_ok = unsafe { (*core::ptr::addr_of_mut!(serial::SERIAL)).init() };
    if !st.con_out.is_null() {
        unsafe { (*st.con_out).print("xnuil: loading, see COM1 for detail\r\n") };
    }

    println!();
    println!(
        "xnuil bootloader (serial loopback {})",
        if serial_ok { "ok" } else { "FAILED" }
    );

    // Where our own image landed, which is the number gdb needs to make sense of
    // a bootloader backtrace.
    let loaded_image = unsafe { bs.handle_protocol::<LoadedImage>(image, &LOADED_IMAGE_GUID)? };
    let device_handle = unsafe { (*loaded_image).device_handle };
    println!(
        "[boot] image base {:#018x} size {:#x}",
        unsafe { (*loaded_image).image_base } as u64,
        unsafe { (*loaded_image).image_size },
    );

    let (framebuffer, fb_range) = probe_graphics(bs)?;
    let kernel = load_kernel(bs, device_handle)?;
    let (initrd_ptr, initrd_len) = load_initrd(bs, device_handle)?;

    println!(
        "[boot] kernel phys {:#018x} virt {:#018x} size {:#x} entry {:#018x}",
        kernel.phys_base, kernel.virt_base, kernel.size, kernel.entry,
    );

    let stack_phys =
        bs.allocate_pages(MT_KERNEL_STACK, (KERNEL_STACK_SIZE / PAGE_SIZE) as usize)?;
    let rsdp = unsafe { st.find_rsdp() }.unwrap_or(0);
    println!("[boot] rsdp {rsdp:#018x}");

    // ---- Everything below here must allocate before ExitBootServices ----

    let map_buffer = alloc_slice(bs, MemoryType::LOADER_DATA, bs.memory_map_size()?)?;
    let probe = bs
        .get_memory_map(map_buffer)
        .map_err(|(status, _)| BootError::Firmware(status))?;

    let max_phys = handoff::highest_address(&probe, fb_range).next_multiple_of(LARGE_PAGE_SIZE);
    let region_capacity = probe.len() + REGION_SLACK;
    println!(
        "[boot] {} memory descriptors, address space to {:#x}",
        probe.len(),
        max_phys,
    );

    let mut tables = PageTables::new(bs, paging::pool_pages_for(max_phys), MT_PAGE_TABLES)?;
    build_address_space(&mut tables, max_phys, &kernel, stack_phys, fb_range)?;
    println!(
        "[boot] page tables at {:#018x}, {} of {} pool pages used, nx {}",
        tables.pml4,
        tables.pages_used(),
        tables.pool_pages,
        if tables.nx_available() {
            "on"
        } else {
            "unavailable"
        },
    );

    let regions_bytes = region_capacity * size_of::<MemoryRegion>();
    let (regions_phys, _) = bs.allocate_bytes(MT_BOOT_INFO, regions_bytes)?;
    let (info_phys, _) = bs.allocate_bytes(MT_BOOT_INFO, size_of::<BootInfo>())?;

    println!("[boot] exiting boot services");

    // ---- No allocation and no firmware calls past this line ----

    let final_map = handoff::exit_boot_services(bs, image, map_buffer)?;

    let regions = unsafe {
        core::slice::from_raw_parts_mut(regions_phys as *mut MemoryRegion, region_capacity)
    };
    let region_count = handoff::build_regions(&final_map, regions, fb_range);

    let info = info_phys as *mut BootInfo;
    unsafe {
        info.write(BootInfo {
            magic: BOOT_MAGIC,
            version: BOOT_VERSION,
            _reserved: 0,
            regions_ptr: regions_phys + PHYSICAL_MEMORY_OFFSET,
            regions_len: region_count as u64,
            framebuffer,
            physical_memory_offset: PHYSICAL_MEMORY_OFFSET,
            kernel_phys_base: kernel.phys_base,
            kernel_virt_base: kernel.virt_base,
            kernel_size: kernel.size,
            kernel_stack_top: KERNEL_STACK_TOP,
            kernel_stack_size: KERNEL_STACK_SIZE,
            // Direct-map, like everything else here except `rsdp_addr`.
            initrd_ptr: if initrd_ptr == 0 {
                0
            } else {
                initrd_ptr + PHYSICAL_MEMORY_OFFSET
            },
            initrd_len,
            rsdp_addr: rsdp,
            uefi_system_table: system_table as u64,
            max_phys,
        });
    }

    println!("[boot] {region_count} regions, entering kernel");

    // The BootInfo pointer is handed over as a direct-map address: the kernel
    // tears down the identity map, and a physical pointer would become a fault.
    unsafe {
        handoff::enter_kernel(
            tables.pml4,
            KERNEL_STACK_TOP,
            kernel.entry,
            info_phys + PHYSICAL_MEMORY_OFFSET,
        )
    }
}

/// Allocate `bytes` and hand back a zeroed slice over them.
fn alloc_slice(
    bs: &BootServices,
    ty: MemoryType,
    bytes: usize,
) -> Result<&'static mut [u8], Status> {
    let (addr, pages) = bs.allocate_bytes(ty, bytes)?;
    let len = pages * PAGE_SIZE as usize;
    unsafe {
        core::ptr::write_bytes(addr as *mut u8, 0, len);
        Ok(core::slice::from_raw_parts_mut(addr as *mut u8, len))
    }
}

/// Find a linear framebuffer and describe it in the kernel's terms.
fn probe_graphics(bs: &BootServices) -> Result<(FramebufferInfo, FramebufferRange), BootError> {
    let gop = match unsafe { bs.locate_protocol::<GraphicsOutput>(&GOP_GUID) } {
        Ok(ptr) if !ptr.is_null() => ptr,
        _ => return Err(BootError::NoGraphicsOutput),
    };
    let gop = unsafe { &mut *gop };

    // A missing preferred mode is not a failure: whatever the firmware already
    // selected is a perfectly good framebuffer.
    let switched = unsafe { gop.set_preferred_mode(PREFERRED_WIDTH, PREFERRED_HEIGHT) };

    let mode = unsafe { gop.current_mode() };
    let info = unsafe { *mode.info };
    let channels = info.channels().ok_or(BootError::UnusableFramebuffer)?;
    let [
        (red_shift, red_size),
        (green_shift, green_size),
        (blue_shift, blue_size),
    ] = channels;

    let framebuffer = FramebufferInfo {
        address: mode.framebuffer_base + PHYSICAL_MEMORY_OFFSET,
        size: mode.framebuffer_size as u64,
        width: info.horizontal_resolution,
        height: info.vertical_resolution,
        stride: info.pixels_per_scan_line,
        bpp: 32,
        red_shift,
        red_size,
        green_shift,
        green_size,
        blue_shift,
        blue_size,
        _reserved: [0; 2],
    };

    println!(
        "[boot] framebuffer {}x{} stride {} at {:#018x} ({} bytes), r{}:{} g{}:{} b{}:{}{}",
        framebuffer.width,
        framebuffer.height,
        framebuffer.stride,
        mode.framebuffer_base,
        framebuffer.size,
        red_shift,
        red_size,
        green_shift,
        green_size,
        blue_shift,
        blue_size,
        if switched { ", mode changed" } else { "" },
    );

    let range = FramebufferRange {
        start: mode.framebuffer_base,
        end: mode.framebuffer_base + mode.framebuffer_size as u64,
    };
    Ok((framebuffer, range))
}

/// Read one file off the ESP into pages of `memory_type`.
///
/// Returns `None` when the file is not there, which only the caller can decide
/// how to feel about: a missing kernel is fatal, a missing init is not.
fn read_file<'a>(
    bs: &BootServices,
    device: Handle,
    path: &str,
    memory_type: MemoryType,
) -> Result<Option<&'a mut [u8]>, BootError> {
    let fs = unsafe { bs.handle_protocol::<SimpleFileSystem>(device, &SIMPLE_FILE_SYSTEM_GUID)? };

    let mut root: *mut File = core::ptr::null_mut();
    unsafe { ((*fs).open_volume)(fs, &mut root) }.ok()?;

    let mut path_buf = [0u16; 128];
    let ucs2 = ascii_to_ucs2(path, &mut path_buf);
    let Ok(file) = (unsafe { (*root).open(ucs2) }) else {
        return Ok(None);
    };
    let file = unsafe { &mut *file };

    let info = unsafe { file.info()? };
    let buffer = alloc_slice(bs, memory_type, info.file_size as usize)?;
    let want = info.file_size as usize;
    let read = unsafe { file.read(&mut buffer[..want])? };
    unsafe { file.close() };

    if read as u64 != info.file_size {
        return Err(BootError::ShortRead {
            expected: info.file_size,
            actual: read,
        });
    }
    println!("[boot] read {path} ({read} bytes)");

    Ok(Some(&mut buffer[..read]))
}

/// Read the kernel off the ESP and place its segments.
fn load_kernel(bs: &BootServices, device: Handle) -> Result<elf::LoadedKernel, BootError> {
    // The kernel is read into LOADER_DATA rather than its own type: `elf::load`
    // copies the segments out into MT_KERNEL_IMAGE and this buffer is finished
    // with, so it becomes reclaimable Bootloader memory like everything else.
    let image = read_file(bs, device, KERNEL_PATH, MemoryType::LOADER_DATA)?
        .ok_or(BootError::MissingKernel)?;
    Ok(elf::load(bs, image, MT_KERNEL_IMAGE)?)
}

/// Read the initramfs, if there is one.
///
/// Unlike the kernel, this is left exactly where it was read, in memory labelled
/// so `reclaim` leaves it alone -- the kernel parses the archive long after the
/// bootloader is gone, and releasing a frame does not zero it.
///
/// Absence is reported and survivable: a kernel that refuses to boot without a
/// shell is worse than one that says why it has none.
///
/// One archive rather than a file each, and the reason is `handoff::classify`:
/// adjacent regions of the same kind are coalesced, so several `MT_INITRD`
/// allocations that happen to abut merge into one and the memory map stops
/// being able to say where one file ends.
fn load_initrd(bs: &BootServices, device: Handle) -> Result<(u64, u64), BootError> {
    match read_file(bs, device, INITRD_PATH, MT_INITRD)? {
        Some(image) => Ok((image.as_ptr() as u64, image.len() as u64)),
        None => {
            println!("[boot] no {INITRD_PATH}; the kernel will run without userspace");
            Ok((0, 0))
        }
    }
}

/// Lay out the address space the kernel wakes up in.
fn build_address_space(
    tables: &mut PageTables,
    max_phys: u64,
    kernel: &elf::LoadedKernel,
    stack_phys: u64,
    fb: FramebufferRange,
) -> Result<(), paging::PagingError> {
    // 1. Identity map. This exists purely so the `mov cr3` in `enter_kernel` and
    //    the instructions after it keep executing: they run from a low address
    //    the firmware chose. It is therefore NOT marked NX, unlike everything
    //    else here. The kernel tears it down once it owns its own mappings.
    tables.map_large_range(0, 0, max_phys, PRESENT | WRITABLE)?;

    // 2. Direct map: all of physical memory, readable at a fixed offset. This is
    //    how the kernel reaches page tables, the framebuffer and the memory map
    //    after the identity map is gone. Data only, so NX.
    tables.map_large_range(
        PHYSICAL_MEMORY_OFFSET,
        0,
        max_phys,
        PRESENT | WRITABLE | NO_EXECUTE,
    )?;

    // 3. The framebuffer is MMIO, not RAM. Mark it uncacheable in both maps so
    //    writes actually reach the device. Rounding to 2 MiB can pull a little
    //    neighbouring RAM into the uncached range; that costs some speed and
    //    nothing else, and beats reprogramming the PAT this early.
    if fb.start != fb.end {
        let start = fb.start & !(LARGE_PAGE_SIZE - 1);
        let end = fb.end.next_multiple_of(LARGE_PAGE_SIZE);
        let len = end - start;
        tables.map_large_range(start, start, len, PRESENT | WRITABLE | NO_CACHE)?;
        tables.map_large_range(
            PHYSICAL_MEMORY_OFFSET + start,
            start,
            len,
            PRESENT | WRITABLE | NO_CACHE | NO_EXECUTE,
        )?;
    }

    // 4. The kernel image, one 4 KiB mapping per segment so the linker script's
    //    permission split survives into the page tables: text stays read-only
    //    and executable, everything else is NX.
    for segment in kernel.segments() {
        let mut flags = PRESENT;
        if segment.writable() {
            flags |= WRITABLE;
        }
        if !segment.executable() {
            flags |= NO_EXECUTE;
        }
        let phys = kernel.phys_base + (segment.virt_start - kernel.virt_base);
        tables.map_range(
            segment.virt_start,
            phys,
            segment.virt_end - segment.virt_start,
            flags,
        )?;
    }

    // 5. The kernel stack, immediately below the image. The page below *that* is
    //    deliberately left unmapped: it is the guard page, and it is the whole
    //    reason the stack is mapped separately instead of being reached through
    //    the direct map.
    tables.map_range(
        KERNEL_STACK_BOTTOM,
        stack_phys,
        KERNEL_STACK_SIZE,
        PRESENT | WRITABLE | NO_EXECUTE,
    )?;

    Ok(())
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    println!("[boot] PANIC: {info}");
    loop {
        unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) };
    }
}
