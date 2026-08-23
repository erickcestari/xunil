//! Small wrappers over the instructions and registers the kernel touches
//! directly.

/// Halt with interrupts disabled and stay there.
///
/// `hlt` alone is not enough: an NMI or machine check can wake the CPU, and
/// falling out of the loop would run whatever follows.
pub fn halt_forever() -> ! {
    loop {
        unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) };
    }
}

pub fn disable_interrupts() {
    unsafe { core::arch::asm!("cli", options(nomem, nostack)) };
}

macro_rules! read_control_register {
    ($name:ident, $reg:literal) => {
        pub fn $name() -> u64 {
            let value: u64;
            unsafe {
                core::arch::asm!(
                    concat!("mov {}, ", $reg),
                    out(reg) value,
                    options(nomem, nostack, preserves_flags),
                );
            }
            value
        }
    };
}

read_control_register!(read_cr0, "cr0");
read_control_register!(read_cr3, "cr3");
read_control_register!(read_cr4, "cr4");

/// CPU brand string from CPUID leaves `0x8000_0002..=0x8000_0004`, or `None`
/// when the CPU does not implement them.
///
/// The caller supplies the buffer; the kernel has no allocator yet.
pub fn brand_string(buffer: &mut [u8; 48]) -> Option<&str> {
    let max_extended = unsafe { cpuid(0x8000_0000) }.0;
    if max_extended < 0x8000_0004 {
        return None;
    }
    for (i, leaf) in (0x8000_0002u32..=0x8000_0004).enumerate() {
        let (a, b, c, d) = unsafe { cpuid(leaf) };
        for (j, word) in [a, b, c, d].into_iter().enumerate() {
            buffer[i * 16 + j * 4..i * 16 + j * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    core::str::from_utf8(&buffer[..end]).ok().map(str::trim)
}

/// # Safety
/// `leaf` must be one the CPU implements; check `cpuid(0)` / `cpuid(0x8000_0000)`
/// first.
unsafe fn cpuid(leaf: u32) -> (u32, u32, u32, u32) {
    let (eax, ebx, ecx, edx);
    unsafe {
        // LLVM reserves rbx, so it has to be saved and restored around cpuid
        // rather than named as an operand.
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "mov {ebx:e}, ebx",
            "pop rbx",
            ebx = out(reg) ebx,
            inlateout("eax") leaf => eax,
            lateout("ecx") ecx,
            lateout("edx") edx,
            options(nostack, preserves_flags),
        );
    }
    (eax, ebx, ecx, edx)
}
