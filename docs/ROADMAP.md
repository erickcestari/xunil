# Roadmap

Each phase is a self-contained change that leaves the kernel bootable. The
gotcha column is the part that costs an evening if you meet it unprepared.

## Phase 0 — boot ✅

UEFI bootloader with hand-written protocol bindings, ELF64 loader, page-table
builder, higher-half handoff, serial and framebuffer consoles.

## Phase 1 — GDT, TSS, IDT ✅

Our own GDT (null, kernel code/data, user data/code, TSS), a TSS with IST
stacks, and a 256-entry IDT. Entry is naked assembly building a full
15-register `TrapFrame`, not `extern "x86-interrupt"`: that ABI is still
unstable and exposes no general-purpose registers, and phase 6 needs the full
frame anyway. Faults print a decoded error code, every register and a
frame-pointer backtrace. `just test` runs it all and exits with a status.

> The user selectors sit in the order `sysret` assumes, because it derives `cs`
> and `ss` from `STAR[63:48]` rather than reading them; the order is wrong-able
> in a way that stays invisible until phase 7. `#DF` runs on IST1 — with the
> IST index set to 0 the stack-overflow test triple-faults instead, which is
> worth reproducing once.
>
> Three things cost real time here, all of them in the harness rather than the
> kernel. `-no-shutdown` makes QEMU pause rather than exit, which silently
> swallows the debug-exit device. `timeout` puts QEMU in a background process
> group, where `-serial stdio` calling `tcsetattr` earns it a SIGTTOU and stops
> it dead — visible only from an interactive terminal, so `just test` redirects
> stdin from `/dev/null`. And `isr_common` needs `cld`: the System V ABI wants
> the direction flag clear on entry, an interrupt does not clear it, and a
> compiler-generated `rep movsb` in a handler would run backwards.

## Phase 2 — physical frame allocator ✅

A bitmap, one bit per 4 KiB frame, carved out of the largest `Usable` region and
reached through the direct map. `alloc` / `free` / `is_free` / `stats`, single
frames, always zeroed. 16 KiB of metadata for a 512 MiB machine.

> The bitmap starts as all *ones* and bits are cleared only for memory the map
> positively describes as usable, so a region nobody accounted for stays
> un-allocatable rather than being handed out. Coverage stops at the highest
> usable byte (`0x1fec5000` here) rather than at the top of the mapped address
> space; sizing to 4 GiB would spend 128 KiB describing MMIO that will never be
> a frame.
>
> Two things are reserved *after* the usable regions are released, because they
> overlap what was just freed: everything below 1 MiB (legacy structures, and
> SMP will want a real-mode trampoline down there; it also makes physical zero
> permanently invalid) and the bitmap's own frames.
>
> `Bootloader` and `PageTables` are 44 MiB of perfectly good RAM that stays
> reserved: the page tables we are running on are in it. Phase 3 reclaims them,
> and `is_free` is how it proves it did — a question a free list cannot answer
> about a specific frame without a scan.

Correction to what this file used to say: the IST stacks should *not* move onto
the allocator. They have to exist before anything can fault, which means before
the allocator exists, and `memory::init` deliberately runs after
`arch::x86_64::init` so an allocator bug is a page-fault dump rather than a
triple fault. They stay `.bss` statics for the boot CPU; secondary CPUs get
allocated ones when SMP arrives and the allocator is long since trusted.

## Phase 3 — paging ownership ✅

The kernel writes its own page tables and moves onto them. A mapper over the
direct map — `translate` / `map` / `map_large` / `protect` / `unmap`, and
splitting a 2 MiB leaf into 512 4 KiB entries — then a fresh PML4 built from
allocator frames with **no identity map**, a pre-flight check, one `mov cr3`,
and 44.5 MiB of `Bootloader` and `PageTables` back on the pile. Free memory goes
from 460 MiB to 505 MiB. The framebuffer becomes write-combining through the
PAT, and the kernel's own text stops being writable through its direct-map
alias.

> The pre-flight is the phase. Every range the kernel cannot survive losing —
> the three image sections, the stack, the exact `rsp` we are standing on,
> `BootInfo`, the region array, the frame bitmap, the framebuffer and the new
> PML4 seen through its own direct map — is translated through *both* trees and
> required to agree, and the guard page is required to resolve to nothing.
> Comparing against the live tables rather than against written-down
> expectations means there is nothing to keep up to date, and it is also the
> proof that dropping the identity map is safe: every entry is a higher-half
> address, so if they all still resolve, nothing that mattered was reaching
> memory through a low one. Without it a missing mapping is a triple fault on
> the next instruction fetch — no output, and under `-no-reboot` an exit status
> of 0 that the harness can only call "qemu exited 0". Build and switch landed
> in one commit and drop-the-identity-map in the next, so a machine that went
> quiet would have had one commit to bisect against.
>
> Bit 63 is *reserved*, not "no execute", until `EFER.NXE` is set. The
> bootloader sets it only behind its own CPUID check and keeps the answer
> private, so the kernel re-derives rather than inherits: get this wrong and
> every access faults, including the page-fault handler's own instruction fetch.
>
> Bit 7 is `PS` in a page directory and `PAT` in a page table. A
> write-combining 4 KiB page therefore has bit 7 set, and a level-blind
> `is_huge()` would read it as a 2 MiB page and mask the address wrong — a bug
> that only appears once the PAT lands, several commits after the walker looked
> finished. `Level` has no `Pt` variant, so the question cannot be asked.
>
> `Flags` is positive: `EXECUTABLE`, not `NO_EXECUTE`. A forgotten flag then
> gives a read-only, non-executable page instead of an executable one. Real W^X
> is more than the image split the bootloader already did — the identity map was
> writable *and* executable over every byte of RAM, and even after dropping it
> the kernel's text was still writable through the direct map. An alias makes
> permissions decorative.
>
> `MT_BOOT_INFO` was classified as `Bootloader`, and `reclaim` iterates the very
> region array it would have been freeing. Releasing a frame does not zero it,
> so the loop survives and the corruption arrives later, from an unrelated
> `alloc`. `MemoryKind::BootInfo` and `BOOT_VERSION = 3` exist for that one bug;
> those frames come back in phase 4, once there is a heap to copy the map into.
>
> `mov cr3` and `invlpg` must not carry `options(nomem)`, unlike the
> control-register reads the macro above them generates. And the console is the
> fault reporter while half of it is now a mapping: a fault inside a framebuffer
> write leaves the console lock held, `report`'s first `println!` spins on it
> forever, and taking it by force is only half a fix — the reporter then writes
> to the same broken framebuffer and recurses into a triple fault. It switches
> the framebuffer off when it notices it faulted while reporting. Serial is port
> I/O and cannot page fault.
>
> Write-combining is **not** the order-of-magnitude win this file used to claim.
> Measured under KVM, `clear()` costs ~339k cycles WC against ~354k UC — about
> 4%. QEMU's framebuffer is host RAM, so there is nothing for a write-combining
> buffer to save; the win is real on hardware where the framebuffer is a PCIe
> BAR and every uncached write is a round trip to the device. It does nothing
> for `scroll()` either way, which `copy_within`s and therefore *reads*: WC
> reads are as uncached as UC ones. The fix for scrolling is a back buffer in
> RAM, which wants phase 4.

## Phase 4 — kernel heap ✅

A bump allocator, then a coalescing free list, behind `GlobalAlloc`. `Vec` and
`Box` work. The heap is one fixed 16 MiB region mapped at init and never grown,
which is what lets the allocator be a leaf: it takes one lock, calls nothing,
and there is no lock order to get wrong.

With a heap, the three things phase 3 deferred land too. `unmap` frees the page
tables it empties. The memory map is copied into a `Vec` the kernel owns, so the
last 8 KiB of the handoff goes back. And the framebuffer console keeps a copy of
the screen in RAM, so scrolling stops reading over the bus.

> `INVLPG` invalidates **all** paging-structure-cache entries for the current
> PCID, regardless of which linear address they correspond to (SDM 4.10.4.1),
> and no new entry can be created below a parent whose `P` flag is 0
> (SDM 4.10.3.2). So freeing a page table needs no `cr3` reload — but every
> structural store must happen *before* the single `invlpg`, and the frames must
> go back to the allocator *after* it. Flush first and clear the parent second,
> which is what the code did while only leaves were changing, and there is a
> window where a speculative walk re-caches a pointer to a table about to be
> freed. Reloading `cr3` would not have saved you: the invariant is the
> ordering, not the instruction. On more than one core it is neither, and a
> freed table frame cannot be reused until a shootdown has run — phase 6's
> problem.
>
> This phase does *not* need the use count this file predicted. A 512-entry scan
> has no second source of truth to keep in step, and `split` — which installs
> 512 present entries in one loop — is exactly what a counter would have been
> wrong about.
>
> A PML4 entry, once added, is never removed. That keeps the store that could
> clear slot 256 unwriteable, and every table in the mapper is reached *through*
> the direct map that slot provides. Phase 7 gives each process a PML4 with the
> kernel's upper slots copied in: adding a kernel slot afterwards means a
> process cannot see a new mapping, while removing one leaves every process
> pointing at a freed frame.
>
> `&'static BootInfo` is `Copy`. It cannot be moved out of a scope, dropped, or
> shadowed in any way the compiler will police, so "we are finished with the
> handoff" is not something a comment or a function call can enforce — only not
> being in scope. That is why `kmain` is two lines and `run` does not take one.
> It needs enforcing because getting it wrong is silent: releasing a frame
> clears a bit and nothing else, so a stale read succeeds and returns the right
> answer, and only once something else allocates the frame does it start
> returning `regions_len == 0` — "this machine has no memory map" rather than a
> fault.
>
> Nothing on the panic path may allocate *or deallocate*. The back buffer is
> leaked and held as `&'static mut [u32]` for exactly that: `disable_framebuffer`
> runs when the fault reporter finds it faulted while reporting a fault, which
> includes faulting inside the allocator with the heap lock held, and dropping a
> `Vec` there is a hang — which is silence, the worst outcome available. For the
> same family of reason, never allocate while holding `CONSOLE`: allocation
> failure panics, the panic path seizes the console and locks it again, and two
> live `&mut Console` is undefined behaviour rather than untidiness.
>
> `extern crate alloc` needs no `-Z build-std`, no feature gate and no
> `#[alloc_error_handler]` — `liballoc` ships precompiled for
> `x86_64-unknown-none` exactly as `core` does, and the default error handler
> has been stable since 1.68. Allocation failure is
> `panic!("memory allocation of N bytes failed")` through the ordinary handler.
>
> A back buffer has to be *primed by reading the screen*, not filled with
> background. It is attached once the heap exists, forty lines into the boot
> report, so a blank one has the first scroll blit background over everything
> printed so far. Nothing faults; the output just vanishes the first time it
> exceeds one screen.
>
> And the back buffer is **slower here**, which is worth stating plainly.
> Measured under KVM, a scroll costs ~790k cycles with it against ~230k without
> — three and a half times worse. QEMU's framebuffer is host RAM, so the read it
> was invented to avoid was never crossing a bus and the blit is pure added
> work. It is kept because scrolling happens perhaps fifty times in a boot, so
> the whole difference is about thirteen milliseconds, and because the direction
> reverses where the framebuffer is a PCIe BAR. The boot report prints how long
> priming took — 1.9M cycles under KVM against 32M under TCG for the same three
> megabytes — so the ratio comes from wherever this is actually running. Same
> shape as phase 3's write-combining claim, which collapsed the same way.
>
> Both remainders of a carved block need the minimum-size rule, not just the
> leading one. An eight-byte tail cannot describe itself and is gone forever.

Wants: freeing a `Vec`-sized run of frames back to back is still 512 separate
`is_free` bits; a contiguous `alloc_contiguous` would let the direct map serve
2 MiB mappings without the mapper. `MemoryKind::BootInfo` is reclaimed, but
`AcpiReclaimable` still is not — phase 5 parses those tables and can free them
after.

## Phase 5 — interrupts and time

Mask the legacy PIC, parse the ACPI MADT through the RSDP already in
`BootInfo`, enable the local APIC, calibrate the LAPIC timer against the PIT,
and provide `uptime()` / `sleep()`.

> Keep an 8259 fallback — remap to 0x20/0x28, PIT mode 3. Thirty lines, and it
> is what tells you whether a silent machine is an APIC bug or something else.
> The spinlock in `kernel/src/sync.rs` needs an interrupt-disabling variant the
> moment handlers can take locks.

Wants back: `cpu::enable_interrupts`, dropped in phase 1 for having no safe
caller. The IDT already uses interrupt gates, so `IF` is handled correctly the
moment this lands.

## Phase 6 — tasks and context switching

`Task` with its own kernel stack, `switch_to` in `naked_asm!` saving the
callee-saved set and swapping `rsp`. Cooperative first, then preemption driven
by the timer IRQ.

> Preemptive switching happens on the interrupt frame, not the C ABI frame —
> which phase 1 already built: `trap::TrapFrame` is the complete register set
> and `dispatch` can rewrite any of it, `rip` included.

## Phase 7 — userspace and syscalls

Ring-3 mappings, `SYSCALL` / `SYSRET` via `IA32_STAR`, `IA32_LSTAR`,
`IA32_FMASK`, a per-CPU block reached through `swapgs`, and an ELF64 loader that
can reuse the logic already in `boot/src/elf.rs`.

> `IA32_FMASK` must clear `IF`: `syscall` does not disable interrupts by itself,
> and an interrupt arriving on the user stack before `swapgs` is a root exploit.
> Validate every user pointer against the user half before dereferencing it —
> and generalise the one-shot fault interception in `kernel/src/selftest.rs`
> into a real exception table while doing it.
>
> `swapgs` also belongs in `isr_common`, conditional on the saved `cs`; phase 1
> deliberately left it out because nothing lives in `GS.base` yet. Note that
> `gdt::reload_segments` zeroes the FS and GS bases as a side effect of writing
> their selectors, so the per-CPU block must be installed strictly after it.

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
