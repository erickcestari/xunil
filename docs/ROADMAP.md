# Roadmap

Each phase is a self-contained change that leaves the kernel bootable. The
gotcha column is the part that costs an evening if you meet it unprepared.

## Phase 0 — boot ✅

UEFI bootloader with hand-written protocol bindings, ELF64 loader, page-table
builder, higher-half handoff, serial and framebuffer consoles.

## Phase 1 — GDT, TSS, IDT

Our own GDT (null, kernel code/data, user code/data, TSS), `ltr`, and a
256-entry IDT with `extern "x86-interrupt"` handlers. Page-fault handler decodes
`cr2` and the error-code bits.

> The user selectors have to sit in the order `sysret` assumes, because it
> derives `cs` and `ss` from `STAR[63:48]` rather than reading them. Getting the
> order wrong is invisible until phase 7. Give the double-fault handler its own
> IST stack, or a stack overflow becomes a triple fault with no diagnostics.

Wants back: `read_cr2`, removed in phase 0 for having no caller yet.

## Phase 2 — physical frame allocator

Bitmap over the `Usable` regions in `BootInfo`, with the bitmap itself placed in
the largest usable region and reached through the direct map.

> `Bootloader`-kind regions are 44 MiB of perfectly good RAM, and they are *not*
> free yet: the page tables we are running on live in `PageTables`, and the
> firmware structures we may still want live in `Bootloader`. Both become
> reclaimable at the end of phase 3, not before.

## Phase 3 — paging ownership

A mapper over the direct map: `map` / `unmap` / `translate`, real W^X, guard
pages, 4 KiB splitting of 2 MiB entries. Then **drop the identity map**, and
reclaim `Bootloader` and `PageTables`.

> Unmapping the identity map is the first change that can kill the kernel with
> no output at all. Prove every access has moved to the direct map first.
> Framebuffer pages are currently uncacheable because that was cheap; this is
> where they become write-combining via the PAT, which is worth roughly an order
> of magnitude on `clear()`.

## Phase 4 — kernel heap

Bump allocator, then a free-list, behind `GlobalAlloc`. `extern crate alloc`
becomes usable.

> Everything after this gets `Vec` and `Box`. Nothing before it should.

## Phase 5 — interrupts and time

Mask the legacy PIC, parse the ACPI MADT through the RSDP already in
`BootInfo`, enable the local APIC, calibrate the LAPIC timer against the PIT,
and provide `uptime()` / `sleep()`.

> Keep an 8259 fallback — remap to 0x20/0x28, PIT mode 3. Thirty lines, and it
> is what tells you whether a silent machine is an APIC bug or something else.
> The spinlock in `kernel/src/sync.rs` needs an interrupt-disabling variant the
> moment handlers can take locks.

## Phase 6 — tasks and context switching

`Task` with its own kernel stack, `switch_to` in `naked_asm!` saving the
callee-saved set and swapping `rsp`. Cooperative first, then preemption driven
by the timer IRQ.

> Preemptive switching happens on the interrupt frame, not the C ABI frame.
> Build cooperative switching first and get it right; retrofitting is worse.

## Phase 7 — userspace and syscalls

Ring-3 mappings, `SYSCALL` / `SYSRET` via `IA32_STAR`, `IA32_LSTAR`,
`IA32_FMASK`, a per-CPU block reached through `swapgs`, and an ELF64 loader that
can reuse the logic already in `boot/src/elf.rs`.

> `IA32_FMASK` must clear `IF`: `syscall` does not disable interrupts by itself,
> and an interrupt arriving on the user stack before `swapgs` is a root exploit.
> Validate every user pointer against the user half before dereferencing it.

## Phase 8 — PS/2 keyboard

The 8042 controller on ports `0x60` and `0x64`, IRQ1, scancode set 1 decoded to
keycodes, modifier tracking, a ring buffer, and a blocking `read()`.

> The handler stays short: push the scancode and get out. Decoding belongs in a
> task, not in an interrupt.

## Phase 9 — the shell

`xsh`, with a line editor and builtins (`help`, `mem`, `ps`, `uptime`, `clear`,
`echo`, `peek`). Kernel-mode first, then a ring-3 ELF.

> The bootloader already knows how to read files off the ESP. Extend it to pass
> an initramfs in `BootInfo` rather than inventing a second way to get bytes
> into the kernel.
