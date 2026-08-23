# xnuil

linux ⇄ xnuil

An x86-64 teaching kernel written in Rust, `no_std`, with **zero dependencies** —
including the UEFI bootloader, which is also ours. `core` is the only crate
either binary links against.

```
$ just run-kvm
```

## What exists today (phase 0)

A UEFI application boots, loads the kernel off the ESP, builds page tables, and
enters a higher-half kernel that reports what it was handed:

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

phase 0 complete: halting.
```

Everything goes to COM1 *and* to a framebuffer text console.

## Layout

| Path | What it is | Target |
|---|---|---|
| `boot_info/` | The `#[repr(C)]` handoff ABI. Compiled into both binaries, so it cannot drift. | any |
| `boot/` | UEFI application: our own protocol bindings, ELF loader, page-table builder. | `x86_64-unknown-uefi` |
| `kernel/` | The kernel: console, serial, spinlock, arch glue. | `x86_64-unknown-none` |

The bootloader's `src/uefi/` is the interesting part: `EFI_BOOT_SERVICES`,
`EFI_SYSTEM_TABLE`, GOP and the file protocols, declared field by field with
their offsets asserted at compile time against the UEFI 2.10 specification.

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
   `-- report CPU, handoff and memory map
```

Two details in there are load-bearing and easy to get wrong:

- **The identity map is not NX.** The instruction after `mov cr3` is still
  bootloader code running at a low, firmware-chosen address. Mark that mapping
  no-execute, or drop it entirely, and the CPU triple-faults on the next fetch.
- **`&BootInfo` is a direct-map pointer, not a physical one.** The kernel unmaps
  the identity map in a later phase, and a low pointer would fault the moment it
  does. Everything handed across — the region array, the framebuffer — is
  `phys + 0xffff800000000000`.

## Build and run

See [docs/TESTING.md](docs/TESTING.md) for the full set, including gdb and KVM
caveats. The short version:

```sh
just              # build, stage an ESP, boot under OVMF
just run-kvm      # same, hardware-accelerated
just run mem=2G   # any recipe takes a memory size
just debug        # halted, gdb stub on :1234
just info         # prove the two images have the right shape
just lint         # clippy on both targets, warnings denied
```

Requires `cargo` (nightly, pinned in `rust-toolchain.toml`), `qemu`, and OVMF.
Nothing needs root. `mkfs.fat` is only needed for `just img`, which writes a real
disk image for physical hardware; the QEMU path hands the ESP over as a
directory through QEMU's `vvfat` driver instead.

## Roadmap

See [docs/ROADMAP.md](docs/ROADMAP.md). Next up: GDT, TSS and an IDT.

## Third-party content

No code dependencies. `kernel/src/console/font.rs` contains bitmap glyphs
extracted from the [Spleen](https://github.com/fcambus/spleen) font
(BSD-2-Clause); the licence text is reproduced in that file.

---

*This project was created with heavy assistance from LLMs. Might freeze/hang or
otherwise corrupt host machine, run at your own risk.*