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

/// Bit 9 of `RFLAGS`: whether maskable interrupts are accepted.
pub const RFLAGS_IF: u64 = 1 << 9;

/// Clear `IF`.
///
/// Deliberately without `options(nomem)`, unlike most of this file. `cli` is the
/// opening of a critical section, and telling the compiler it touches no memory
/// lets it move loads and stores across the boundary the instruction exists to
/// draw. Nor `preserves_flags`: modifying `IF` is the entire point.
pub fn disable_interrupts() {
    unsafe { core::arch::asm!("cli", options(nostack)) };
}

/// Set `IF`.
///
/// Written in phase 1 and deleted in the same phase for having no safe caller.
/// Four phases later there is one.
///
/// # Safety
/// Only sound once there is an IDT with every vector filled and an interrupt
/// controller whose state the kernel chose. Enabling before either means a
/// device delivers something at a vector nothing is ready for.
pub unsafe fn enable_interrupts() {
    unsafe { core::arch::asm!("sti", options(nostack)) };
}

/// Halt until the next interrupt.
///
/// The one halt that does not clear `IF` first, because clearing it would leave
/// nothing able to wake the CPU again.
pub fn halt() {
    unsafe { core::arch::asm!("hlt", options(nomem, nostack, preserves_flags)) };
}

pub fn interrupts_enabled() -> bool {
    read_rflags() & RFLAGS_IF != 0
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

/// Switch address spaces.
///
/// # Safety
/// `value` must be a well-formed PML4 physical address whose tree maps the
/// instruction after this one, the current stack, and everything the fault path
/// touches. There is no recovering from getting this wrong: the CPU triple
/// faults on the next instruction fetch and the machine resets with no output.
///
/// Note the missing `nomem`, unlike the reads above. Loading `cr3` changes what
/// every subsequent memory access means, so the compiler must not be told this
/// touches no memory -- it would happily hoist a load across the switch.
pub unsafe fn write_cr3(value: u64) {
    unsafe {
        core::arch::asm!("mov cr3, {}", in(reg) value, options(nostack, preserves_flags));
    }
}

/// Drop one page's translation from the TLB.
///
/// Also without `nomem`, and for a sharper reason: this has to stay ordered
/// after the store to the page-table entry it invalidates.
pub unsafe fn invlpg(address: u64) {
    unsafe {
        core::arch::asm!("invlpg [{}]", in(reg) address, options(nostack, preserves_flags));
    }
}

pub const IA32_EFER: u32 = 0xc000_0080;
pub const IA32_PAT: u32 = 0x0000_0277;
/// `EFER.NXE`. Bit 63 of a page-table entry is a *reserved* bit until this is
/// set, not a no-execute bit.
pub const EFER_NXE: u64 = 1 << 11;
/// System Call Extensions: without it, `syscall` is `#UD` in long mode.
pub const EFER_SCE: u64 = 1 << 0;

/// Selector bases `syscall` and `sysret` derive their `cs` and `ss` from.
pub const IA32_STAR: u32 = 0xc000_0081;
/// Where `syscall` jumps.
pub const IA32_LSTAR: u32 = 0xc000_0082;
/// Bits `syscall` clears in `rflags`.
pub const IA32_FMASK: u32 = 0xc000_0084;

/// # Safety
/// `msr` must be one the CPU implements; reading a missing MSR is a `#GP`.
pub unsafe fn rdmsr(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
    ((high as u64) << 32) | (low as u64)
}

/// # Safety
/// `msr` must exist and `value` must be legal for it. A reserved bit is a `#GP`,
/// and several of these MSRs change how every memory access behaves.
pub unsafe fn wrmsr(msr: u32, value: u64) {
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nostack, preserves_flags),
        );
    }
}

/// Does this CPU implement the NX bit? CPUID leaf `0x8000_0001`, EDX bit 20.
pub fn has_nx() -> bool {
    if unsafe { cpuid(0x8000_0000) }.0 < 0x8000_0001 {
        return false;
    }
    unsafe { cpuid(0x8000_0001) }.3 & (1 << 20) != 0
}

/// Does this CPU implement `syscall`/`sysret`? Leaf `0x8000_0001`, EDX bit 11.
///
/// Universally true on x86-64 -- long mode was introduced with it -- and asked
/// anyway, because the alternative to asking is a `#UD` on the first `syscall`
/// with nothing to explain it.
pub fn has_syscall() -> bool {
    if unsafe { cpuid(0x8000_0000) }.0 < 0x8000_0001 {
        return false;
    }
    unsafe { cpuid(0x8000_0001) }.3 & (1 << 11) != 0
}

/// Does this CPU have a local APIC? CPUID leaf 1, EDX bit 9.
pub fn has_apic() -> bool {
    unsafe { cpuid(1) }.3 & (1 << 9) != 0
}

/// Does this CPU implement the page attribute table? CPUID leaf 1, EDX bit 16.
pub fn has_pat() -> bool {
    unsafe { cpuid(1) }.3 & (1 << 16) != 0
}

/// A random number from the CPU, or `None` if it has no generator. CPUID leaf 1,
/// ECX bit 30.
pub fn random() -> Option<u64> {
    if unsafe { cpuid(1) }.2 & (1 << 30) == 0 {
        return None;
    }
    // It can run dry for a moment. Intel's advice is to try 10 times.
    for _ in 0..10 {
        let value: u64;
        let ok: u8;
        // SAFETY: the CPU has the instruction, and it touches no memory.
        unsafe {
            core::arch::asm!(
                "rdrand {value}",
                "setc {ok}",
                value = out(reg) value,
                ok = out(reg_byte) ok,
                options(nomem, nostack),
            );
        }
        if ok != 0 {
            return Some(value);
        }
    }
    None
}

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

read_control_register!(read_cr2, "cr2");

/// The current stack pointer.
///
/// Only meaningful as "somewhere inside the stack in use right now" -- by the
/// time the caller reads it, `rsp` has already moved. That is enough for the
/// one thing it is for: checking that the stack is mapped where it is expected
/// to be.
/// The timestamp counter, serialised against earlier instructions.
///
/// `lfence` first because `rdtsc` is not ordered against anything: without it
/// the CPU is free to read the counter before the work being measured has
/// finished, which makes short measurements read as absurdly fast.
///
/// A cycle count, not a wall clock. It is only comparable against another
/// reading on the same machine, which is all anything here wants it for --
/// phase 5 brings a real clock.
pub fn rdtsc() -> u64 {
    let (low, high): (u32, u32);
    unsafe {
        core::arch::asm!(
            "lfence",
            "rdtsc",
            out("eax") low,
            out("edx") high,
            options(nomem, nostack),
        );
    }
    ((high as u64) << 32) | (low as u64)
}

pub fn read_rsp() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

pub fn read_rflags() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!("pushfq; pop {}", out(reg) value, options(nomem, preserves_flags));
    }
    value
}

macro_rules! read_segment_register {
    ($name:ident, $reg:literal) => {
        pub fn $name() -> u16 {
            let value: u16;
            unsafe {
                core::arch::asm!(
                    concat!("mov {0:x}, ", $reg),
                    out(reg) value,
                    options(nomem, nostack, preserves_flags),
                );
            }
            value
        }
    };
}

read_segment_register!(read_cs, "cs");
read_segment_register!(read_ss, "ss");

/// The operand of `lgdt` / `lidt` / `sgdt` / `sidt`: a 16-bit limit followed
/// immediately by a 64-bit base, with no padding between them.
#[repr(C, packed)]
pub struct DescriptorTablePointer {
    pub limit: u16,
    pub base: u64,
}

const _: () = assert!(size_of::<DescriptorTablePointer>() == 10);

impl DescriptorTablePointer {
    /// `limit` is the size of the table in bytes *minus one*, which is why this
    /// takes the size and does the subtraction in one place.
    pub const fn new(base: u64, size: usize) -> Self {
        Self {
            limit: (size - 1) as u16,
            base,
        }
    }
}

/// # Safety
/// `pointer` must describe a well-formed GDT that stays alive and unmodified
/// for as long as the CPU is using it.
pub unsafe fn lgdt(pointer: &DescriptorTablePointer) {
    unsafe {
        core::arch::asm!("lgdt [{}]", in(reg) pointer, options(readonly, nostack, preserves_flags));
    }
}

/// # Safety
/// `pointer` must describe a well-formed IDT that stays alive and unmodified
/// for as long as the CPU is using it.
pub unsafe fn lidt(pointer: &DescriptorTablePointer) {
    unsafe {
        core::arch::asm!("lidt [{}]", in(reg) pointer, options(readonly, nostack, preserves_flags));
    }
}

/// Load the task register.
///
/// # Safety
/// `selector` must index a present, available 64-bit TSS descriptor in the
/// currently loaded GDT.
pub unsafe fn ltr(selector: u16) {
    unsafe {
        core::arch::asm!("ltr {0:x}", in(reg) selector, options(nostack, preserves_flags));
    }
}
