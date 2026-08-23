# Testing xnuil in a VM

xnuil is UEFI-only, so every run needs OVMF firmware. On Arch that is
`edk2-ovmf`; the files land in `/usr/share/edk2/x64/`. Adjust `ovmf_code` and
`ovmf_vars` at the top of the `justfile` if your distribution puts them
elsewhere (Debian and Fedora use `/usr/share/OVMF/`).

## Why there is no disk image

The ESP is handed to QEMU as a **directory**:

```
-drive format=raw,file=fat:rw:build/esp
```

QEMU's `vvfat` driver synthesises a FAT volume from it on the fly, so
`just esp` is a `cp` and nothing more. No `mkfs.fat`, no loop mount, no root.
Rebuild, rerun, and the firmware sees the new kernel.

`build/esp` must contain exactly:

```
build/esp/EFI/BOOT/BOOTX64.EFI   <- our bootloader; the fallback path firmware boots
build/esp/xnuil/kernel.elf       <- what the bootloader opens
```

OVMF also needs a **writable** copy of its variable store, which is why `just
esp` copies `OVMF_VARS.4m.fd` into `build/` once. Pointing the pflash drive at
the system file directly fails, or worse, succeeds and modifies it.

## The recipes

```sh
just run              # software emulation (TCG)
just run-kvm          # hardware virtualisation
just run-headless     # no window, serial only
just run mem=2G       # every run recipe takes a memory size
just debug            # halted at reset, gdb stub on :1234
just gdb              # attach to the above with kernel symbols
```

`just run` leaves the guest running after the kernel halts — `-no-shutdown` is
deliberate, so a triple fault does not vanish in a reset loop. Quit with
`Ctrl-A X` in the terminal, or close the QEMU window.

## TCG versus KVM

Use KVM by default; it reaches the banner in about a second where TCG takes
several.

**But instruction tracing only works under TCG.** These do nothing useful with
`-enable-kvm`:

```
-d int            # every interrupt and exception taken
-d cpu_reset      # the CPU state at each reset: how you read a triple fault
-d guest_errors   # firmware and hardware misuse
-singlestep
```

So the rule is: develop under KVM, and the moment something faults, re-run under
`just debug`, which is TCG and writes all three to `build/qemu.log`.

If `/dev/kvm` is not writable:

```sh
sudo usermod -aG kvm $USER   # then log out and back in
```

`-cpu host` exposes features the kernel has not enabled yet — XSAVE, AVX, and
friends. If a future phase misbehaves *only* under KVM, narrow it with a
conservative model first:

```sh
qemu-system-x86_64 ... -enable-kvm -cpu qemu64,+x2apic
```

## Reading a triple fault

A triple fault reboots the machine, and with `-no-reboot` QEMU exits instead.
The evidence is in `build/qemu.log`:

```sh
just debug          # in one terminal; it waits for gdb, press c in gdb or just quit gdb
grep -n "check_exception\|Triple fault\|CPU Reset" build/qemu.log | head
```

`-d cpu_reset` dumps the full register set at the reset. `RIP` points at the
instruction *after* the one that faulted, which for this kernel is nearly always
one of two things:

- an instruction fetch just after `mov cr3`, meaning the new page tables do not
  map the code that is running — see the identity-map note in the README;
- a fault with no IDT loaded, which is everything before phase 1 lands.

## Source-level debugging

```sh
just debug     # terminal 1: QEMU halted at reset, stub on :1234
just gdb       # terminal 2: attaches, loads kernel symbols, breaks on kmain
```

Once stopped:

```
(gdb) bt
(gdb) frame 1
(gdb) print *boot_info
(gdb) print/x $cr3
(gdb) x/8gx $cr3 + 0xffff800000000000    # walk the PML4 through the direct map
```

`print *boot_info` needs `frame 1` when the top frame is an inlined helper.

Debugging the **bootloader** is fiddlier, because UEFI relocates it to an
address the linker did not know about. `efi_main` prints its own image base over
serial for exactly this reason:

```
[boot] image base 0x000000001dd21000 size 0x8000
```

Feed that to gdb:

```
(gdb) add-symbol-file target/x86_64-unknown-uefi/release/xnuil-boot.efi \
        -s .text 0x1dd21000+<.text RVA from objdump -h>
```

In practice serial `println!` beats this almost every time, which is why the
port comes up on the bootloader's third line.

## Headless and CI

```sh
qemu-system-x86_64 ... -display none -serial file:build/serial.log
```

For automated tests, phase 1 onward will use QEMU's debug-exit device:

```
-device isa-debug-exit,iobase=0xf4,iosize=0x04
```

The kernel writes a byte to port `0xf4` and QEMU exits with `(code << 1) | 1`,
so a test run gets a real exit status instead of a timeout.

## Checking the images

```sh
just info
```

- The kernel must be `Type: EXEC` (not `DYN` — that would mean
  `relocation-model=static` did not take and the bootloader would need to apply
  relocations it does not implement).
- Three `LOAD` segments at `0xffffffff80000000`, flagged `R E`, `R`, `RW`. That
  split is what the bootloader turns into W^X page permissions.
- The bootloader must be `pei-x86-64`.
- `cargo tree` must show nothing but the `boot_info` path dependency.

## Real hardware

```sh
sudo pacman -S dosfstools mtools
just img
sudo dd if=build/xnuil.img of=/dev/sdX bs=4M status=progress oflag=sync
```

Boot with Secure Boot off. There is no serial port on most modern machines, so
the framebuffer console stops being a convenience and becomes the only output.
