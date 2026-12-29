# xnuil

linux ⇄ xnuil

A small x86-64 kernel written in Rust to learn how kernels work. It is `no_std`
and has no third-party dependencies. The UEFI bootloader is also written here.

It boots, sets up memory, interrupts and a scheduler, runs programs in ring 3
(user mode), and gives you a shell:

```
xsh. `help` for the commands.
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

`peek` reads kernel memory. It works in the kernel's shell and is refused in the
user mode one.

## Run it

You need `rustup`, `just`, `qemu` and OVMF (UEFI firmware for QEMU).
`rust-toolchain.toml` selects the nightly toolchain and the targets.

The OVMF paths at the top of the `justfile` are the Arch ones (`edk2-ovmf`).
Change them if your distribution puts the files somewhere else.

```sh
just              # build and boot in QEMU
just run-kvm      # same, but faster (needs KVM)
just test         # run the kernel self-tests
just test-server  # boot, and check that its server answers
just debug        # boot halted, waiting for gdb
just gdb          # attach to it, from another terminal
```

While it runs, `ncat localhost 7777` from another terminal connects to
`hello-server`, a user mode program. Type `hello` and it answers `world`.

Type `help` at the prompt to see the commands. To quit, type
`shutdown`, or press `Ctrl-A` and then `X` in the terminal.

## What happens at boot

1. The firmware starts our bootloader, `BOOTX64.EFI`.
2. The bootloader reads `kernel.elf` and the user programs from the boot
   partition.
3. It builds temporary page tables, exits the UEFI boot services and jumps to
   `kmain` in `kernel/src/main.rs`.
4. The kernel sets up its console and its GDT, TSS and IDT.
5. It sets up the frame allocator, its own page tables and the heap, then frees
   the memory the bootloader used.
6. It reads the ACPI tables, starts the timer and turns interrupts on.
7. It starts the scheduler and the shell.

The kernel runs at `0xffffffff80000000`. All physical memory is also mapped at
`0xffff800000000000`, which is how the kernel reaches any physical address.

## Layout

| Path | What it is |
|---|---|
| `boot/` | The UEFI bootloader |
| `boot_info/` | The data the bootloader passes to the kernel |
| `kernel/` | The kernel |
| `elf/` | ELF parser, used by the bootloader and the kernel |
| `shell/` | The shell code, used in both kernel and user mode |
| `user/` | The user mode programs: `xsh`, `hello-server`, and `xnuil-init`, which crashes on purpose |
| `net/` | The network stack, with an example server that runs on Linux. See [net/README.md](net/README.md) |

## What is missing

It uses only one CPU. The locks depend on that, see `kernel/src/sync.rs`.

There is no disk driver or filesystem. Programs come from an archive that the
bootloader loads into memory.

Programs can accept TCP connections but not open them, and only one of them can
listen at a time.

## More docs

- [docs/ROADMAP.md](docs/ROADMAP.md): each phase in detail.
- [docs/TESTING.md](docs/TESTING.md): all the recipes, debugging with gdb,
  reading a triple fault, and running on real hardware.

## The steps to build it

The kernel was built in this order. Each step needs the ones before it, and the
kernel still boots after each one. Paths without a top-level directory are
inside `kernel/src/`.

| Phase | What was added | Why it is needed | Where to look |
|---|---|---|---|
| 0. Boot | A UEFI program that loads the kernel, builds the first page tables and jumps to it | The firmware can't load our kernel by itself | `boot/`, `boot_info/`, `main.rs` |
| 1. Faults | GDT, TSS and IDT, the tables the CPU uses for segments, stacks and interrupts | Without them, any bug resets the machine with no message | `arch/x86_64/{gdt,idt,trap}.rs` |
| 2. Physical memory | A bitmap with one bit per 4 KiB frame | The kernel has to know which RAM is free | `memory/frame.rs` |
| 3. Paging | The kernel's own page tables, replacing the bootloader's | It controls what is mapped, writable and executable | `memory/{paging,table}.rs` |
| 4. Heap | An allocator, so `Vec` and `Box` work | Later steps need data whose size isn't known at compile time | `heap/` |
| 5. Interrupts and time | ACPI tables, the local APIC, a timer and a clock | The timer is what later lets the kernel take the CPU back from a task | `acpi.rs`, `time.rs`, `arch/x86_64/{apic,pic,pit}.rs` |
| 6. Tasks | A stack per task, context switching and a scheduler | More than one thing can run on one CPU | `sched.rs`, `task/` |
| 7. User mode | Ring 3, system calls and an address space per program | A program can crash without taking the kernel with it | `process.rs`, `uaccess.rs`, `arch/x86_64/syscall.rs`, `user/` |
| 8. Keyboard | A PS/2 driver, and tasks that sleep until a key arrives | The kernel can wait for input | `drivers/ps2.rs`, `input.rs`, `arch/x86_64/ioapic.rs` |
| 9. Shell | `xsh`, and an archive to load programs from | You can use the kernel from a prompt | `shell/`, `shell.rs`, `initrd.rs` |
| 10. Cleanup | Finished tasks give their memory back, and the serial port can receive | Programs can be run again and again without leaking memory | `sched.rs`, `process.rs`, `drivers/serial.rs` |

[docs/ROADMAP.md](docs/ROADMAP.md) has the details of each phase, including the
bugs and what cost time. Read a phase there before reading its code.

## Third-party content

No code dependencies. `kernel/src/console/font.rs` has bitmap glyphs from the
[Spleen](https://github.com/fcambus/spleen) font (BSD-2-Clause).

---

*This project was created with heavy assistance from LLMs. Might freeze/hang or
otherwise corrupt host machine, run at your own risk.*
