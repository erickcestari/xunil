# xnuil

linux ⇄ xnuil

An x86-64 teaching kernel written in Rust, `no_std`, with **zero dependencies** —
including the UEFI bootloader, which is also ours. `core` is the only crate
either binary links against.

```
$ just run-kvm
```

## What exists today (phase 10)

A UEFI application boots, loads the kernel off the ESP, and enters a higher-half
kernel that then takes over completely: its own descriptor tables, its own frame
allocator, its own page tables, its own heap, its own interrupt controller, its
own scheduler, and its own keyboard. Nothing the bootloader built is still in
use — not even the handoff struct — interrupts are on, a clock is running, and
when it finishes booting it does not halt. It gives you a prompt:

```
xsh. `help` for the commands.
xnuil> run xnuil-init
  ...
xnuil-init: killed by a fault
xnuil> uptime
  up 4.1s, 4118 ticks from the local apic timer
xnuil> peek 0xffffffff80000000
  0xffffffff80000000: 0x000bebe9006a006a  j.j.....
xnuil> ring3
xsh: the console is ring 3's now.

xsh, and this time in ring 3. `help` for the commands.
xnuil$ peek 0xffffffff80000000
  0xffffffff80000000: not readable from here
```

The same shell, at two privilege levels. The builtins are one crate both
binaries link; the difference is that one reaches the machine by calling
functions and the other by making system calls — and `peek` is where that stops
being an implementation detail.

Before that, it idles:

```
xnuil bootloader (serial loopback ok)
[boot] image base 0x000000001dd21000 size 0x8000
[boot] framebuffer 1024x768 stride 1024 at 0x0000000080000000 (3145728 bytes), r16:8 g8:8 b0:8
[boot] read \xnuil\kernel.elf (166080 bytes)
[boot] kernel phys 0x000000001dcf2000 virt 0xffffffff80000000 size 0x6000 entry 0xffffffff8000091c
[boot] rsdp 0x000000001f77e014
[boot] 105 memory descriptors, address space to 0x100000000
[boot] page tables at 0x000000001dcc8000, 16 of 26 pool pages used, nx on
[boot] exiting boot services
[boot] 34 regions, entering kernel

  xnuil 0.1.0 -- x86-64, no_std, no dependencies
  console: 128x48 chars
...
       free now 461.2 MiB

frame allocator
  bitmap        0x0000000001780000  16.0 KiB (4 frames)
  frames        130757 total, 125113 free, 5644 used
  covering      510.7 MiB, 488.7 MiB allocatable
  reclaimed      41.6 MiB from the bootloader and its page tables
                  8.0 KiB from the handoff, once it was copied out
  round trip    0x0000000002092000 taken=true zeroed=true returned=true

address space
  pml4          0x0000000000100000 cr3 0x0000000000100000 (24 table frames)
  features      nx yes  pat yes
  .text         0xffffffff80000000 -> 0x000000001df86000 r-x-- WriteBack 4 KiB
  .rodata       0xffffffff80009000 -> 0x000000001df8f000 r---- WriteBack 4 KiB
  .data         0xffffffff8000d000 -> 0x000000001df93000 rw--- WriteBack 4 KiB
  stack         0xffffffff7fff0000 -> 0x000000001df76000 rw--- WriteBack 4 KiB
  guard         0xffffffff7ffef000 unmapped
  direct map    0xffff800000000000 -> 0x0000000000000000 rw--- WriteBack 2 MiB
  framebuffer   0xffff800080000000 -> 0x0000000080000000 rw--- WriteCombining 4 KiB
  identity      0x000000001df86000 unmapped
  image alias   0xffff80001df86000 -> 0x000000001df86000 r---- WriteBack 4 KiB
  round trip    0xffffff0000000000 -> Frame(0x0000000002092000) wrote=true protected=true unmapped=true
  tables        27 -> 25 across the unmap, 2 freed

heap
  region        0xffffc00000000000  16.0 MiB
  in use          8.0 KiB after a 1024-element vec and a box
  box at        0xffffc00000300360   vec contents ok=true   live=4

acpi
  revision      2
  tables        FACP APIC HPET MCFG WAET BGRT
  local apic    0xfee00000   8259s present: true
  cpus          1 (1 enabled)
    acpi id 0   apic id 0
  io apic 0     0xfec00000 covering gsi 0..
  override      irq 0 -> gsi 2 flags 0x0000
  override      irq 5 -> gsi 5 flags 0x000d

time
  source        local apic timer
  apic timer    1000888000 Hz (bus clock, measured against the pit)
  tsc           3305208400 Hz
  tick          1000 Hz, 0 so far
  uptime        47.347826ms

descriptor tables
  cs 0x0008   ss 0x0010   rflags 0x00000082
  local apic id 0 version 0x14, in service 0, errors 0x00000000
  spurious 0   apic errors 0   unexpected 0
  8259 remapped to 0x20/0x28, masks 0xff/0xff
  idt 256 vectors; int3 taken and returned (0 -> 1)
  round trip    slept 20.00007ms for a requested 20ms, 20 ticks

tasks
  current       TaskId(0)
  tasks         2 total, 2 runnable
    TaskId(0)  boot     Running
    TaskId(1)  idle     Runnable
    TaskId(2)  kbd      Blocked
  round trip    2 switches across one yield, 642 cycles

phase 9 complete: there is a shell.
```

Everything goes to COM1 *and* to a framebuffer text console. That table is read
back out of the page tables rather than restated from the handoff, so when the
two disagree it is visible: `identity ... unmapped` is the low mapping the
bootloader left behind and the kernel took away, and `image alias` is the
kernel's own text seen through the direct map, read-only so that the
permissions on the line above it are not decorative.

A fault is now a report rather than a reboot:

```
=============== EXCEPTION ===============
#PF page fault   vector 14   error 0x0000000000000000
  read from a non-present page in kernel mode
  cr2 0x00007fffdead0000   cr3 0x000000001dcac000
  rip 0xffffffff800016c2   cs 0x0008   rflags 0x00010082
  rsp 0xffffffff7ffffec0   ss 0x0010
  rax 0x00007fffdead0000  rbx 0xffffffff7fffffb8  rcx 0x0000000000010000
  ...
backtrace:
  [ 0] 0xffffffff800016c2
  [ 1] 0xffffffff800016d0
  resolve with: just sym <address>
```

`just test` checks all of that automatically and exits with a real status.

## Layout

| Path | What it is | Target |
|---|---|---|
| `boot_info/` | The `#[repr(C)]` handoff ABI. Compiled into both binaries, so it cannot drift. | any |
| `boot/` | UEFI application: our own protocol bindings, ELF loader, page-table builder. | `x86_64-unknown-uefi` |
| `kernel/` | The kernel: descriptor tables, trap entry, frame allocator, page tables, heap, ACPI, local and I/O APIC, clock, tasks and a scheduler, syscalls and ring 3, PS/2 keyboard, console, serial, spinlock. | `x86_64-unknown-none` |
| `elf/` | ELF64 header validation and `PT_LOAD` iteration, shared by the bootloader and the kernel. Parsing is shared; placement is not. | any |
| `shell/` | `xsh`: the line editor, the builtins, and a `Host` trait that is the whole of the difference between running in ring 0 and ring 3. | any |
| `user/` | Two ring-3 programs: `xnuil-init`, which exists to be killed on purpose, and `xsh`. | `x86_64-unknown-none` |

The bootloader's `src/uefi/` is the interesting part: `EFI_BOOT_SERVICES`,
`EFI_SYSTEM_TABLE`, GOP and the file protocols, declared field by field with
their offsets asserted at compile time against the UEFI 2.10 specification. The
kernel's `arch/x86_64/{gdt,idt,trap}.rs` does the same for the descriptor tables.

Interrupt entry is naked assembly, not `extern "x86-interrupt"`. One generic
function covers all 256 vectors: the CPU pushes an error code for ten of them
and not for the other 246, so each stub pushes a dummy when the CPU did not.
From there every vector has an identical frame and there is a single dispatcher.

```rust
#[unsafe(naked)]
unsafe extern "C" fn isr<const VECTOR: u64>() {
    naked_asm!(
        ".if {has_error} == 0",
        "push 0",
        ".endif",
        "push {vector}",
        "jmp {common}",
        has_error = const pushes_error_code(VECTOR) as u64,
        vector = const VECTOR,
        common = sym isr_common,
    )
}
```

`isr_common` then saves all fifteen general-purpose registers, so a fault dump
can print them and phase 6 can preempt from a timer interrupt without rewriting
any of it.

## Boot sequence

```
firmware
   |
   v
BOOTX64.EFI (boot/)
   |-- disable the 5-minute watchdog     (it will reset you mid-breakpoint)
   |-- bring up COM1                     (the only console that survives step 6)
   |-- Graphics Output Protocol          -> framebuffer geometry + channel masks
   |-- LoadedImage -> SimpleFileSystem   -> read \xnuil\kernel.elf
   |-- parse ELF64, place PT_LOADs in one contiguous physical block
   |-- allocate a 64 KiB kernel stack
   |-- build a fresh PML4:
   |      identity   0.. 4 GiB           executable, so `mov cr3` survives
   |      direct map 0xffff800000000000  NX, how the kernel reaches physical memory
   |      kernel     0xffffffff80000000  4 KiB pages, W^X from the ELF p_flags
   |      stack      just below it, with an unmapped guard page beneath
   |-- allocate every handoff buffer     (there is no allocator after the next step)
   |-- GetMemoryMap / ExitBootServices, retrying on a stale map key
   |-- translate EFI descriptors into MemoryRegions, sort, coalesce
   v
mov cr3 ; mov rsp ; jmp kmain(rdi = &BootInfo)
   |
   v
kmain (kernel/)
   |-- validate magic and version, or refuse to run
   |-- serial + framebuffer console
   |-- our own GDT, a TSS with IST stacks, a 256-entry IDT
   |-- a frame allocator over the usable regions   <- after the IDT, so a bug
   |-- our own page tables:                           in it faults rather than
   |      direct map 0xffff800000000000  2 MiB        triple-faulting
   |      kernel     0xffffffff80000000  4 KiB, W^X from the linker's sections
   |      stack      just below it, guard page intact
   |      no identity map                         <- checked, then mov cr3
   |-- a 16 MiB heap, mapped once           <- `Vec` and `Box` work from here
   |-- copy the memory map into a Vec       <- the last read of the handoff
   |-- free the bootloader's 41.6 MiB, and then the handoff's own 8 KiB
   |-- remap and mask the legacy 8259s     <- before anything can set IF
   |-- parse the ACPI tables into Vecs     <- the MADT: cpus, io apics, overrides
   |-- bring up the local APIC, calibrate its timer and the TSC against the PIT
   |-- report everything measured          <- before the sti, so it survives one
   |-- sti                                 <- and the self-tests run live
   |-- adopt the boot context as task 0, spawn idle
   `-- task 0 exits; the scheduler has it from here
```

Three details in there are load-bearing and easy to get wrong:

- **The bootloader's identity map is not NX.** The instruction after its
  `mov cr3` is still bootloader code running at a low, firmware-chosen address.
  Mark that mapping no-execute, or drop it there, and the CPU triple-faults on
  the next fetch. The *kernel* has no such problem and builds no identity map:
  it has run entirely in the higher half since its first instruction.
- **`&BootInfo` is a direct-map pointer, not a physical one.** This is why. The
  kernel drops the identity map, and a low pointer faults the moment it does.
  Everything handed across — the region array, the framebuffer — is
  `phys + 0xffff800000000000`.
- **A preempted task's interrupt frame lives on its own stack.** That is why
  each task gets one, and why `switch_to` only saves six registers: everything
  else is already on the stack it is leaving, waiting for an `iretq` that has
  not happened yet.
- **Switching `cr3` is checked before it is done.** Every range the kernel
  cannot survive losing is translated through the old tables and the new ones
  and required to agree. A missing mapping is otherwise a triple fault on the
  next instruction fetch: no message, no backtrace, and an exit status of 0.
- **`kmain` is two lines, and that is enforcement.** `&'static BootInfo` is
  `Copy`, so it cannot be moved, dropped or shadowed in a way the compiler will
  police. The kernel copies what it needs into a `Machine`, frees the memory the
  handoff arrived in, and continues in a function that does not take one —
  because a stale read would not fault, it would quietly succeed.

## Build and run

See [docs/TESTING.md](docs/TESTING.md) for the full set, including gdb and KVM
caveats. The short version:

```sh
just              # build, stage an ESP, boot under OVMF
just run-kvm      # same, hardware-accelerated
just run mem=2G   # any recipe takes a memory size
just test         # run the self-tests, exit 0 or non-zero
just test-pit     # the same suite, driven onto the 8259 + 8254 fallback
just debug        # halted, gdb stub on :1234
just sym <addr>   # resolve a backtrace address to file and line
just info         # prove the two images have the right shape
just lint         # clippy on both targets, warnings denied
```

Requires `cargo` (nightly, pinned in `rust-toolchain.toml`), `qemu`, and OVMF.
Nothing needs root. `mkfs.fat` is only needed for `just img`, which writes a real
disk image for physical hardware; the QEMU path hands the ESP over as a
directory through QEMU's `vvfat` driver instead.

## Roadmap

See [docs/ROADMAP.md](docs/ROADMAP.md). Eleven phases, 0 through 10, and each one
records what actually cost time rather than what the plan said — including the
several occasions where injecting a bug on purpose found a different one.

The obvious thing it does not have is a second CPU. Every lock in the tree rests
on `IF` clear meaning mutual exclusion, which `kernel/src/sync.rs` says out loud:
*"on one CPU those are the same statement, and the difference between them is the
whole of SMP."*

## Third-party content

No code dependencies. `alloc` and `core` both ship with the toolchain; nothing
third-party is linked, which `just info` checks. `kernel/src/console/font.rs`
contains bitmap glyphs
extracted from the [Spleen](https://github.com/fcambus/spleen) font
(BSD-2-Clause); the licence text is reproduced in that file.

---

*This project was created with heavy assistance from LLMs. Might freeze/hang or
otherwise corrupt host machine, run at your own risk.*