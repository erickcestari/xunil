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

## Phase 5 — interrupts and time ✅

`IF` is set. The legacy PIC is remapped and masked, the ACPI tables are parsed
into memory the kernel owns, the local APIC is up, its timer is calibrated
against the PIT, and `uptime()` / `sleep()` work. There is a full 8259 + 8254
fallback and `just test-pit` runs the whole suite on it.

On QEMU: APIC bus clock 1.0009 GHz against a nominal 1 GHz, TSC 3.305 GHz
against a host that is exactly that.

> **Two clocks, and the tick is not the clock.** The APIC has one pending bit
> per vector, so two expiries with `IF` clear collapse into one delivered
> interrupt — the second tick is not late, it is gone. This is the phase that
> turns interrupts on and also the phase that holds `IF` clear around a console
> scroll, measured in phase 4 at 790k cycles under KVM and 32M under TCG. So
> `uptime` reads the timestamp counter and `TICKS` answers a different question:
> is the timer firing at all? Both are printed, because the gap between them is
> the only symptom a missed end-of-interrupt produces.
>
> **End-of-interrupt is a property of the source, not the vector.** The fallback
> delivers on the same vector 0x20 and wants the PIC told, not the APIC.
> Acknowledging the wrong controller retires an unrelated in-service bit, and the
> mismatch that follows pins the processor priority forever: everything at or
> below it stops arriving, the machine keeps running, and nothing says so. Miss
> a real one and you get there by a shorter route. The spurious vector gets no
> acknowledgement at all — it sets no in-service bit, so an EOI there retires
> somebody else's.
>
> **The order inside `apic::init` is load-bearing, and the error register is what
> said so.** Masking the LVT entries before writing the spurious register — which
> is what software-enables the APIC — printed `errors 0x00000080`, illegal
> register address: while the APIC is software-disabled its LVT mask bits are
> held set and not fully writable. Hardware enable, software enable, then
> everything else. The same bit catches the other version of that mistake, since
> not every LVT register exists: thermal monitoring arrived with the Pentium 4
> and the corrected-machine-check entry with Nehalem, and the version register's
> `Max LVT Entry` field is what says which are there.
>
> **Remap the PIC before masking it, and before the first `sti`.** The legacy
> mapping puts the master's eight lines on vectors 8 through 15, on top of `#DF`
> and friends — an IRQ0 there is delivered as a double fault and `dispatch`
> believes it. Masking alone leaves two holes: something can arrive between the
> two writes, and the 8259 answers a spurious acknowledge with base + 7 whether
> or not that line is masked.
>
> **`options(nomem)` on `cli` and `sti` is the one option that breaks a lock.** It
> lets the compiler move the guard's release store across them, and a release
> store orders what came before it, never what comes after — so the window is
> interrupts on with the lock still held. An `IrqSpinLockGuard` must also not
> *own* a `SpinLockGuard`: `Drop::drop` runs before fields drop, so the `sti`
> would fire while the lock was still held, every time.
>
> **PIT mode 1 is hardware-retriggerable.** Writing a count does not start it, so
> a calibration polling for the output waits forever — which the harness reports
> as a timeout and "the kernel never reported". Mode 0 starts on the count write.
> Every poll in this phase carries a deadline for the same reason.
>
> **`sleep` spins rather than halting.** `hlt` waits for an interrupt, and the
> likeliest bug here is one that stops interrupts arriving. Deleting the tick's
> end-of-interrupt to check the tests could fail proved it: halting, the suite
> died at the harness timeout; spinning, it fails in half a minute and names the
> two cases. Phase 6 gets an idle task to yield to, which is when `hlt` is right.
>
> **Everything the ACPI tables are parsed out of is bytes, not structs.** An
> XSDT's entries begin 36 bytes in and are eight wide, so half are not 8-byte
> aligned, and reading one through a `u64` pointer is undefined in the way that
> `lto = true` turns into a fault. Every table is checksummed too — one byte over
> kilobytes is weak evidence of correctness and strong evidence against the
> failure that happens, which is a pointer that led somewhere that was never a
> table.
>
> **Nothing on the interrupt path allocates, prints, or takes a lock.** Ordinary
> interrupts run on the interrupted stack, so the budget is a couple of hundred
> bytes. The tick increments an atomic and writes one register.
>
> `just test-pit` reaches the fallback with `-machine q35,acpi=off` rather than a
> cargo feature: OVMF still boots and still publishes an RSDP, but with no MADT
> behind it — so the *real* fallback runs, in the same binary, instead of a
> compile-time arm that would rot. It found a null dereference on its first run.

Wants: the I/O APIC is parsed and reported but not programmed, which is what
phase 8 needs for IRQ1. `AcpiReclaimable` is still not reclaimed, deliberately —
the FADT lives there and phase 8 wants its `IAPC_BOOT_ARCH` bit to know whether
there is an 8042 at all, so freeing it would delete the answer. x2APIC is
detected and declined rather than used.

## Phase 6 — tasks and context switching ✅

Tasks with their own kernel stacks, `switch_to` in `naked_asm!` saving the six
callee-saved registers and swapping `rsp`, cooperative `yield_now`, and
preemption from the timer. An idle task halts when nothing else can run, `sleep`
yields instead of spinning, and the kernel no longer halts when it finishes
booting — task 0 exits and the machine idles.

A yield round trip measures 642 cycles under KVM and about 47,000 under TCG.

> **The interrupt frame preserves itself, and that is the whole trick.** The
> roadmap said preemptive switching happens on the interrupt frame rather than
> the C ABI frame, and the mechanism is quieter than it sounds: `isr_common`
> already left the frame on the preempted task's *own* stack, and that task's
> own `iretq` restores it whenever it is resumed. `switch_to` never touches it.
> What this actually requires is that every task has its own stack and the timer
> runs on it — true, because `idt::ist_for` gives an interrupt stack to `#DF`
> and NMI and to nothing else.
>
> **There is no floating-point state to save.** `x86_64-unknown-none` is
> `+soft-float` with every SSE and AVX feature disabled, so `switch_to` really
> is six registers and there is no `fxsave` area per task. Worth checking rather
> than assuming: it stops being true the moment anything turns SSE on, and the
> bug then looks like arithmetic going wrong in an unrelated task.
>
> **A new task is started by returning from an interrupt it never took.** The
> alternative — a trampoline ending in `sti` — works and says less. A task
> entered by a `ret` inherits `IF` from the switch, which is always off, so the
> `sti` is load-bearing in a way nothing checks; lose it and one task runs while
> the others look like they were never spawned, with every cooperative test
> still green. An `rflags` literal in a hand-built frame states `IF` set, `DF`
> clear, `NT` clear and `IOPL` zero in one instruction — and `NT` set would make
> `iretq` attempt a task switch and `#GP`. `iretq` pops `rsp` even without a
> privilege change, so the bootstrap frame is reclaimed the moment it is used,
> and phase 7's first entry into ring 3 is the same builder with two selectors
> changed.
>
> **Switching to yourself is not a no-op.** `switch_to` reads its `load`
> argument before it writes through `save`, so a self-switch restores a
> continuation that has already been consumed. The first time, `rsp` is still
> zero and it is a loud fault on an unusable stack; every time after it is a
> plausible stale frame and it is silent. The picker returns nothing rather than
> the current task.
>
> **The run-queue guard is dropped before the switch, by the task that took
> it.** Holding it across would be wrong twice: the lock would be held while a
> different task ran, so the next `schedule` would spin on it with `IF` clear
> forever; and two tasks would hold a live `&mut` to the same queue. What makes
> the window safe is `IF` being clear, not the lock — on one CPU those are the
> same statement, and the difference between them is the whole of SMP. `IF` is
> cleared *before* the lock is taken so the guard's own `reenable` is false, and
> what restores it is a local, because it is a fact about one thread of control
> and there are several now.
>
> **`Vec<Task>` moves its elements.** A `*mut u64` into a task's saved stack
> pointer survives a `spawn` only if the `Task` does not, so the queue holds
> boxes. Clippy objects; clippy is wrong here and the allow says why.
>
> **Acknowledge the tick, then preempt.** `switch_to` does not return for a
> whole scheduling round, so an end-of-interrupt placed after it never happens:
> the in-service bit stays set, the processor priority stays raised, and no
> further timer interrupt is delivered. Preemption would work exactly once, with
> `uptime` still advancing while `ticks` stood still — which is the symptom
> phase 5 built two clocks to make visible.
>
> **Every lock is interrupt-safe now**, not just the console's. Preemption
> widens what a handler can reach: the timer does not take the heap lock, but it
> switches to a task that does. The invariant is one line — a lock held means
> `IF` clear means the holder cannot be preempted means no lock is ever held
> across a switch. Converting the other four changed nothing measurable, because
> `heap::init` maps 4096 pages and `enable_back_buffer` memsets three megabytes
> under a lock but both run before the first `sti` and find `IF` already clear.
> What survives is a rule about the next such caller.
>
> **Task stacks are 64 KiB, matching the boot stack rather than the 16 KiB IST
> stacks**, and the difference in reasoning is the point. An IST stack holds a
> register dump taken on a stack already known to be bad. A task stack has to
> hold everything the task does *and* survive taking a page fault and reporting
> it — fifteen lines through the console, a backtrace, possibly a scroll.
>
> **The backtrace's table was sized for the stacks that exist at boot and
> silently no-ops when full.** With tasks the answer is not a bigger table: a
> backtrace only ever walks the stack it is standing on, so one moving range in
> two atomics replaces the entry the boot stack used to occupy. The fault report
> also names the task now, by arithmetic on the faulting `rsp` rather than by
> asking the scheduler — whose lock the faulting code might be the one holding.
>
> **`hlt` with `IF` clear is not a wait, it is a stop.** Found by injecting the
> bug the "a new task starts interruptible" case exists to catch: the idle task
> saw the tick advance, halted with interrupts disabled, and the suite died at
> the harness timeout instead of naming anything. Idle now checks both that the
> tick has moved and that interrupts are on. Phase 5's warning about `hlt`
> turning a named failure into a timeout applies most sharply in the phase that
> introduces the bugs.

Wants: a task cannot free the stack it is standing on, and there is no
`unmap_pages` anyway, so task stacks leak — 64 KiB apiece, capped by the arena
at 64 tasks. Reaping wants a task that is not the one exiting, which wants the
blocked/wake machinery phase 8 brings. `MAX_TASKS` is a limit on how many can be
named by arithmetic in a fault dump, not on how many can exist.

## Phase 7 — userspace and syscalls ✅

`init.elf` is read off the ESP by the bootloader, mapped into an address space
of its own, and entered in ring 3. It prints through `write`, reports its own
`cs` back as `0x23`, hands the kernel two bad pointers and gets an error for
each, yields, reads the clock, and then deliberately writes to kernel memory —
at which point the kernel kills it and carries on.

The kernel's PML4 grows from 12 table frames to 268, all but a handful of them
empty on purpose. 63 self-tests, up from 50.

> **`USER` is an AND across the walk, and both mistakes are silent in opposite
> directions.** Missing on an intermediate, the program faults on its first
> instruction — loud, and the easy one. Present over a kernel page, ring 3 can
> reach kernel memory: nothing faults, nothing is corrupted, nothing prints. The
> non-obvious half is the *upgrade*: two user pages in one 2 MiB region share a
> page table, and if a supervisor mapping got there first, a create-only walker
> leaves every user page under it unreachable. The upgrade needs an `invlpg`,
> which is the easy flush to lose — nothing about the leaf changed, so nothing
> prompts you to think about the walker's cache.
>
> **A security test that cannot fail looks exactly like one that passes.** The
> first version of the user-page test stayed green with `Entry::table` setting
> `USER` unconditionally, because `reachable_from_ring3` computes what the CPU
> computes — the AND *including the leaf* — and a kernel leaf without `USER` is
> unreachable however permissive the walk above it. The stray bits were
> invisible to the check that appeared to cover them. They matter because they
> are the difference between one mistake and two: with clean intermediates, a
> leaf accidentally mapped `USER` is still unreachable. Injecting the bug now
> reports 280 of them.
>
> **`space: None` has to mean *the kernel's*, not "leave `cr3` alone".** They
> differ only once something else has changed `cr3` — and then a kernel task
> keeps running on a process's tree, which works, because the upper half is
> identical. It works right up until something reads `cr3` and believes the
> answer, and `AddressSpace::active` does exactly that, so nine paging tests
> would have been quietly interrogating a process.
>
> **Pre-populating all 256 kernel PML4 slots costs a megabyte and buys a
> structural guarantee.** Copying the kernel's upper half into a process is only
> sound while that half never changes: phase 6 promised never to *remove* an
> entry, and nothing promised never to *add* one. Giving every slot a PDPT at
> boot means a later kernel mapping lands in a table the processes already
> share. The alternatives — resync on fault, a generation counter — trade the
> megabyte for a mechanism that has to be right, and the failure they are
> guarding against names an address that is plainly mapped when you go and look.
>
> **The `swapgs` predicate does not have to be right; it has to be symmetric.**
> Testing the saved `cs` is not the same question as "is `GS.base` ring 3's".
> Two windows disagree: after `syscall` and before the stub's `swapgs`, `cs` is
> ring 0 while the base is still ring 3's; after that `swapgs` and before the
> stack switch, the base is the kernel's while `rsp` is still ring 3's. `FMASK`
> clearing `IF` shuts maskable interrupts out of both, leaving NMI and `#DF`,
> which have IST stacks — so what remains is only that they would run on the
> wrong base. That is harmless for one reason worth maintaining rather than
> assuming: **nothing reachable from `dispatch` reads `gs:`**. It is a grep. The
> predicate's actual job is to give the same answer on the way out that it gave
> on the way in, or the two bases stay exchanged for good.
>
> **`test byte ptr [rsp + 24], 3`, not a scratch register.** At that point in an
> interrupt there is no free register — every one still holds the interrupted
> code's value, and `entry: all registers survive an interrupt` is the test that
> says so. Flags are being restored by `iretq` anyway.
>
> **DPL 3 in the descriptor is not RPL 3 in the selector.** One says who may use
> the segment, the other says who is asking, and `iretq` refuses to lower
> privilege into a `cs` whose RPL claims ring 0. A bare `USER_CODE` in the
> initial frame is `#GP` with error `0x20` on the very first transition, naming a
> selector that looks perfectly correct.
>
> **Return through `iretq`, not `sysretq`.** Building the syscall frame by hand
> as a `TrapFrame` costs a few pushes and buys three things: a syscall becomes
> preemptible with no further thought, there is one return path so the `swapgs`
> argument covers both entries, and `sysretq`'s hazard disappears — on Intel it
> `#GP`s in ring 0, on the kernel stack, when `rcx` is non-canonical, and `rcx`
> there holds a value ring 3 chose.
>
> **`copy_nonoverlapping` cannot be used for a user pointer.** It compiles to a
> call into `memcpy`, which is ordinary code with no entry in the exception
> table, so a fault inside it is a kernel fault at an address the table has never
> heard of. Substituting it turns the suite into an unrecovered `#PF` — from the
> mechanism whose whole purpose was to prevent one. The hand-written loop is a
> byte at a time and it is the version where the faulting instruction is named.
>
> **The wrapping length is the pointer bug that does not fault.** A length near
> `u64::MAX` added to a legitimate user pointer wraps to a small end address, a
> wrapped compare calls the range comfortably safe, and the copy walks through
> the kernel. `checked_add` is one word and it is the difference.
>
> **A ring-3 fault must kill the task, not the machine** — and immediately, not
> eventually: one bad pointer would otherwise end the test run before the
> terminal `#DF` case ever got to go. Which is also why `init.elf`'s last act is
> a deliberate write into the kernel's half rather than a clean `exit`. A claim
> that is never exercised is not a claim.
>
> **`.pushsection` beats a runtime resume slot.** The one-shot interception in
> `selftest` stashed a resume address in a global because a local label is only
> in scope inside the `asm!` block that defines it — a real constraint, solved at
> the wrong end. Emitting the table entry *from inside the block* solves it at
> assembly time, and it is the only version usable for `copy_from_user`, where
> there is no "before" to arm in. The section has to go *inside* the rodata
> `PT_LOAD`: outside it, it is a hole in the image mapping, reported by a W^X
> test some distance from the cause.
>
> **Phase 7 found a heap bug that had nothing to do with phase 7.** Loading a
> program adds a `Box` and a `String` before the tests run, which shifted the
> free block by eight bytes, and `heap: alignment is honoured` went red.
> `carve` refused any 16-aligned request against a block starting 8 past a
> 16-byte boundary, because the gap it would leave is too small to record as a
> free node — a null pointer against a heap that is 80% empty. It had been
> passing on the layout it happened to get.
>
> **`report::reported` needed a presence bitmask, not value-plus-one.** Ring 3
> reports syscall return codes, an error is `-1`, and `u64::MAX + 1` is
> indistinguishable from silence — in exactly the cases the pointer tests are
> about.
>
> **`RUSTFLAGS` replaces; it does not append.** `.cargo/config.toml` scopes the
> kernel's linker script to `x86_64-unknown-none`, which is also the right target
> for a ring-3 program — so a `user` crate built the ordinary way is linked into
> the higher half and comes out with entry `0x0`. The explicit `RUSTFLAGS=` in
> the recipe has to re-state everything it still wants, including
> `relocation-model=static`: without it the program links as `ET_DYN` and the
> ELF parser rejects it, correctly and confusingly.
>
> **The parser moved; the placement did not.** The bootloader needs its segments
> in one contiguous physical block, because the handoff carries a single
> physical-to-virtual offset. The kernel wants the opposite — scattered frames at
> contiguous virtual addresses. Those were never the same code and merging them
> would have been the wrong abstraction dressed as reuse.
>
> **`just lint` was only ever linting half the kernel.** Adding the selftest
> configuration found an unused parameter waiting in it, and every cfg-gated
> inspection helper since has been kept honest by it.

## Phase 8 — PS/2 keyboard ✅

The 8042 on `0x60` and `0x64`, IRQ1 routed through the I/O APIC where there is
one and the 8259 where there is not, scancode set 1 decoded in a task, and a
`read()` that genuinely sleeps. Typing echoes. 68 self-tests, up from 63.

It is the first phase where the kernel waits for a human, which means it is the
first with a `Blocked` task state and the first where doing nothing is a
decision rather than the end of the program.

> **A missing end-of-interrupt takes the clock with it.** The keyboard's vector
> `0x21` and the timer's `0x20` are in the same APIC priority class, so an
> in-service bit that is never cleared stops the timer too. Phase 5 built two
> clocks to make a missed EOI visible; this is the same failure arriving through
> a device that did not exist then, and the symptom is not "the keyboard stopped"
> but "the machine stopped".
>
> **Which found a real bug in `idle`, three phases old.** It halts when the tick
> has advanced and interrupts are on — and "the tick advanced" is a fact about
> the past. After the timer dies it is still true exactly once, and that once is
> the `hlt` that never returns. Injecting the missing EOI produced a silent
> timeout rather than a red test, which is the outcome `docs/TESTING.md` says to
> treat as a second bug. Idle now also refuses to halt while anything is in
> service, and the same injection reports four named failures instead.
>
> **The tests press keys from inside the kernel.** There is no way in from
> outside: `just test` runs `-display none` with stdin from `/dev/null`, and the
> stdin part is deliberate — `timeout` plus `-serial stdio` on an interactive
> terminal gets QEMU SIGTTOU'd before it executes an instruction. 8042 command
> `0xd2` writes a byte into the controller's output buffer as though the keyboard
> had sent it, IRQ and all, so the case exercises the real controller, the real
> interrupt and the real decoder rather than a synthetic push into a ring.
>
> **The FADT was not merely unqueried, it was unparsed.** Phase 5's note reads as
> though `IAPC_BOOT_ARCH` were sitting there waiting; `acpi.rs` knew one
> signature. The field needs two separate guards — revision at least 3, because
> it did not exist before ACPI 2.0 and the bytes at offset 109 in an older table
> are the tail of `DAY_ALRM`, `MON_ALRM` and `CENTURY`; and a length check,
> because a table can be truncated at any revision. It gates *probing*, not
> believing: a device that answers its own self-test is better evidence than a
> firmware flag, and the flag's real job is knowing whether poking `0x64` is safe
> on a machine where those ports might be something else.
>
> **The 8259 is not a fallback on the APIC path.** `apic::init` masks `LINT0`,
> which is the wire the legacy controller reaches an APIC-enabled CPU through, so
> unmasking IRQ1 there produces a keyboard that never interrupts and no
> indication why. Either the I/O APIC is programmed or there is no keyboard.
> The `acpi=off` path is a different route rather than a degraded one: no MADT,
> so the local APIC is never enabled and the 8259 talks to the CPU directly.
>
> **One vector, two acknowledgements.** `pic::MASTER_BASE + 1` is `0x21`, so IRQ1
> through the 8259 lands there by construction and the I/O APIC is told the same
> number — one dispatch arm, and a handler that does not know which controller
> delivered it. What differs is the EOI, chosen by the route rather than by the
> vector, which is the shape `time::on_tick` already had for a timer that may be
> either.
>
> **Read the data port unconditionally, before the status register.** A handler
> that checks "is there anything there?" and returns early leaves the byte in the
> buffer on any controller that disagrees — and a full output buffer is a
> controller that never raises IRQ1 again. One keystroke works and then the
> keyboard is dead.
>
> **Set the translate bit rather than inheriting it.** The 8042 can turn set 2
> into set 1, and the alternative is asking the keyboard to switch sets with a
> command real hardware is entitled to ignore. A keyboard that ignores it answers
> in set 2 while the decoder reads set 1, which is not a failure — it is wrong
> letters.
>
> **Caps lock is a latch and shift is a level**, which is why they cannot share a
> branch however similar they look, and shift *inverts* caps rather than
> overriding it. Both are one line and both are wrong in a way nobody notices
> until they type a capital.
>
> **The ring drops rather than waits.** A handler that waited for room would be
> waiting for a task that cannot run until it returns, which on one CPU is a
> machine that stops. Dropping is counted and the count is on the report,
> because a dropped scancode and a decoder that lost a key are the same thing
> from the console.
>
> **`wake_all` rather than a waiter set**, and the tempting representation is the
> wrong one: a 64-bit mask indexed by `TaskId` looks exact and is not, because
> `MAX_TASKS` bounds what a fault dump can *name*, not what can exist. Waking
> everything needs no structure, and `wait_until`'s recheck loop is what makes it
> correct. It stops being free with many waiters, which is when to write the set.
>
> **The lost wakeup is the failure with no symptom.** Check the condition, and
> before the state can become `Blocked` the interrupt arrives, wakes nobody, and
> is gone. Nothing faults, nothing prints, the boot report is perfect, and the
> keyboard does nothing. `IF` stays clear from the check to the switch — not a
> lock, because the invariant in `sync` is that no lock is ever held across a
> context switch, and this one switches on purpose.
>
> **A hardcoded task count went stale the moment a task stopped exiting.**
> `sched: exited tasks are not scheduled` waited for the census to fall to two.
> The decoder is `Blocked` forever by design, so the floor is now computed rather
> than written down — otherwise the case goes red for a reason unrelated to what
> it tests.

Wants: the 8259's in-service register is readable through an OCW3 and `idle`
does not read it, so the fallback path can still wedge the way the APIC path no
longer does. Reaping exited tasks is now unblocked — the machinery phase 6 asked
for exists — and still wants an `unmap_pages` that does not.

## Phase 9 — the shell ✅

`xsh`, with a line editor and the builtins the roadmap asked for, running
first as a kernel task and then as a ring-3 ELF loaded out of a ustar initramfs.
Typing `peek 0xffffffff80000000` at the first prompt answers with the kernel's
own first instruction; the same line at the second says "not readable from
here". 79 self-tests, up from 68.

The last phase, and the one where six comments left by earlier ones came due:
the `Key` enum's shape, `input::echo`'s replacement, "the syscalls a shell
needs", the initramfs behind the same two `BootInfo` fields, the duplicated
syscall numbers, and `process.rs`'s "a program built somewhere else reaches this
function too. Phase 9 makes that literally true."

> **`just test` reported PASS for code that did not compile.** The recipe sets
> `-uo pipefail` and not `-e`, so a failed `cargo build` did not stop it: the
> `cp` copied the *previous* kernel to the ESP, qemu booted that, and the suite
> ran. Every green run since the recipe was written was evidence about whatever
> last compiled. Found by injecting a syntax error into a parser and watching 74
> tests pass. `|| exit 1` rather than `set -e`, because the qemu line exits
> non-zero on purpose and the recipe reads `$?` to interpret it.
>
> **One console disagreed with itself about one byte.** `write_byte` handled
> `\n`, `\r` and `\t`, so `\x08` fell into the catch-all, drew the replacement
> box glyph and moved the cursor *forward* -- while the same byte on the serial
> half reached a terminal that did the right thing. And `column` was private with
> no accessor, so the cursor was not merely unexposed, it was unrepresentable
> from outside the file. The one piece of luck: `draw_glyph` paints background
> pixels too, so a space was already a full erase.
>
> **Erasing and moving back are two primitives, not one.** After reprinting the
> tail of an edited line the cursor walks back over characters that are still
> there, and erasing on the way rubs out what it just drew. On serial they are
> different byte sequences for the same reason -- a bare `\x08` moves and erases
> nothing, so erasing needs `BS space BS`.
>
> **The two shells share a crate, which is the exception to the duplication
> rule.** The rule says prefer a little duplication and wait for the third
> occurrence; this is the second. It is the case the rule names, because what
> would be duplicated is *knowledge* -- what Backspace does at column zero,
> whether `0x` means hex -- rather than code that happens to look alike. Two
> copies drift, and the drift is invisible until somebody types the case that
> differs.
>
> **A `Host` trait made the shell testable without a shell.** Every builtin and
> the whole editor run against a capture that writes into a buffer: no keyboard,
> no console, no task, no ring 3. Which matters because none of the editor's
> failures fault -- backspace at column zero, insert at the end of a full buffer,
> delete with nothing to the right -- the line just comes out different, and that
> is a thing to assert on rather than to look at.
>
> **`help` is a table the dispatcher is checked against**, because the commonest
> way for a shell's help to be wrong is for it to be written twice. The case runs
> every name it lists and fails if the dispatcher falls through to "not a
> command", then runs one it does not list so the check is not vacuous.
>
> **`mem` could not reach the memory map.** `Machine` is a stack local that `run`
> owns by value for the life of the boot, and a task is handed one `u64`. Leaked
> and passed as that argument: `run` never returns, so the value lives forever
> either way -- what changes is who can see it. Still not a global, because phase
> 4's argument was that scope is the enforcement, and a `&'static` handed to one
> task is a much smaller claim than a static anything can read.
>
> **None of `report.rs` was reusable.** `report_frames` allocates a frame,
> `report_heap` grows a thousand-element `Vec`, `report_paging` maps and unmaps a
> page, `report_tables` takes an `int3` -- because the house rule is that a boot
> which prints a number should have proved the thing behind it. Right once at
> boot, wrong every time somebody types `mem`.
>
> **`peek` walks the page tables rather than reading and recovering.** It cannot
> fault that way, and more usefully it can say *why*: "not canonical" and
> "nothing maps it" are different mistakes, and a `peek` that answers "no" to
> both is not much of a debugging tool. It checks both ends of the eight bytes,
> because a read from the last address of a page reaches into the next one.
>
> **`copy_to_user` is `copy_from_user` with the exception-table entry moved.**
> There the covered instruction is the load, because the store goes into a kernel
> buffer the caller owns; here it is the store, because the load comes out of
> one. Covering the wrong one looks identical, recovers from a fault that would
> be a genuine kernel bug, and does not recover from the one it is for -- which
> is a kernel panic rather than a red test.
>
> **`r10`, not `rcx`, and this is the first call that found out.** The ABI has
> said so since phase 7 -- `syscall` destroys `rcx`, which is where the C ABI
> puts argument four -- and nothing had four arguments until `SYS_INFO`.
>
> **One archive, not N files.** `handoff::classify` coalesces adjacent regions of
> the same kind, so several `MT_INITRD` allocations that happen to abut merge
> into one and the memory map stops being able to say where one file ends.
>
> **`BOOT_VERSION` bumped with no field moving.** The changelog's rule is
> "moves, is added, *or changes meaning*", and this is what that clause is for: a
> stale bootloader hands a fresh kernel one bare ELF where it expects an archive,
> the kernel finds no members, and it quietly runs nothing.
>
> **The archive is the first thing this kernel parses that its own linker did not
> write.** So the name field is NUL-*padded* rather than terminated -- a
> hundred-character name has no terminator and a `CStr`-shaped parser reads into
> the next field -- the octal arithmetic is checked, and every slice goes through
> `get`. Swapping that one for `&archive[..]` turns the truncation case into a
> panic, which is how it was checked.
>
> **The boot report lists the members rather than counting them**, because the
> kernel looks them up by name: a `tar` without `--transform` stores
> `target/x86_64-unknown-none/release/xnuil-init`, which is a perfectly valid
> archive containing nothing the kernel can find.
>
> **Two shells reading one keyboard is one too many.** Both block on the same
> queue, `wake_all` wakes both, and each keystroke goes to one of them. `ring3`
> hands over and the kernel-mode shell exits.
>
> **The end-to-end case runs last, and had to.** `xsh` blocks on the keyboard
> forever once it has run a line, so it is a task that never exits -- and `sched:
> exited tasks are not scheduled` computes a floor for how many of those there
> should be.

Wants: nothing is ever torn down -- no `Drop` anywhere in `kernel/src/`, no
`unmap_pages`, and `sched::exit` leaves the `Box<Task>` and its mapped stack in
place, so a `Process` leaks its frames and its PML4. `MAX_TASKS` bounds total
spawns *ever* rather than live tasks, because `NEXT_ID` is monotonic and both
constructors assert against it, so spawn #65 panics for the whole boot; phase 9
does not reach it because the builtins run in the shell's own task and `ring3`
hands over exactly once. Recycling ids would break `stack_owner`'s
arithmetic-only guarantee, which the fault path depends on. `serial.rs` is still
transmit-only, so `just run-headless` has no way in and the shell is keyboard-
only. And the 8259's in-service register is still unread by `idle`.

## Phase 10 — things end ✅

Nine phases built a machine that starts things; nothing in it had ever stopped.
Address spaces free themselves, exited tasks are reaped, stack slots come back,
programs report how they finished, `run <program>` works from both shells, and
the serial port receives. 86 self-tests, up from 79.

```
xnuil> mem
  frames    130757 total, 124729 free, 6028 used (23.5 MiB)
xnuil> run xnuil-init
  ...
  killed TaskId(7): #PF page fault at rip 0x00000000004000b6
xnuil-init: killed by a fault
xnuil> mem
  frames    130757 total, 124729 free, 6028 used (23.5 MiB)
```

> **The loop bound is the safety property.** `for_process` copies the upper 256
> PML4 entries by *value*, so every process points at the kernel's own PDPTs and
> at everything under them: the direct map, the heap, this code. Freeing one slot
> too far takes the kernel out from under every task including the one doing the
> freeing, and it does not fault at the free. Changing `0..KERNEL_PML4_START` to
> `0..ENTRIES` panics in the allocator with `double free of Frame(0x1da00000)`,
> which is phase 2's assert earning its keep eight phases later.
>
> **`unmap` is not a teardown primitive.** It frees a page table only when it
> empties and stops at the PDPT, so a tree taken apart a page at a time still
> leaks one frame per 512 GiB region and its PML4 -- and it asserts `tables > 0`,
> which is false for every space that did not build what it is dismantling.
>
> **`Drop` over an explicit call, because five error paths were already leaking.**
> `process::load` and `Task::user` dropped whole trees on failure long before
> anything reaped. An `owned` flag is what keeps `active()` -- which reads `cr3`
> -- from dismantling the address space the CPU is standing in.
>
> **A slot is not an id.** `stack_owner` turned an address into a `TaskId` by
> arithmetic with no lock, because the fault path may be reporting on whatever
> holds the scheduler lock. Recycling ids keeps that one line long and makes a
> fault dump, a backtrace and a `ps` name a task that has been replaced by a
> different one wearing the same number. So arithmetic gets as far as the slot
> and one relaxed load says who is in it. `MAX_TASKS` stops bounding spawns-ever.
>
> **The slot goes back after the unmap, never before.** A slot returned while its
> stack is still mapped is a slot the next spawn maps *again*, over pages that
> are already there.
>
> **Statuses go in a bounded ring, which is the zombie question answered by not
> having zombies.** A status left on the task means the reaper cannot free it
> until somebody collects, and nothing collects the ones nobody waited for -- so
> they accumulate as corpses instead of as leaked frames, which is not an
> improvement. Sixteen remembered exits, and the limit is real: a shell that
> waits for the program it just started will never reach it.
>
> **`Fault` is a variant, not a reserved exit code**, because every code is a
> real answer and picking one to mean "crashed" makes a program that exits with
> it indistinguishable from a program that did.
>
> **`wake_all` in `exit` is one line the whole design rests on.** Without it the
> reaper and every `wait_for_exit` are re-checked only when somebody presses a
> key. Removing it turns `sched: exited tasks are not scheduled` red and *then*
> hangs the suite, because `run` waits with no deadline -- which is right for a
> shell, so the first red line is the only thing that locates it. Recorded rather
> than fixed: a `wait_for_exit` that gave up would be wrong for every real caller.
>
> **`Scheduler.current` is an index**, so removing an entry moves it. That is the
> structural reason nothing had ever been removed from that `Vec`.
>
> **The self-tests were already holding a dangling handle.** `Placement`'s doc
> said "the process must not have been torn down" and nothing enforced it, which
> cost nothing while nothing was torn down. The reaper made it a use-after-free,
> because the case that used it runs *after* `wait_for_user` confirms the program
> is dead. It carries the recorded answers now, from the same walk `preflight`
> does. Weaker than a live walk, and the alternative is a case that cannot be
> made sound.
>
> **`preflight` compared against `cr3`.** Its comment said "we are standing on
> the kernel's tree, so this is the real one", true for a kernel task and quietly
> false the moment a ring-3 shell asks the kernel to load something -- where it
> compared two process trees against each other and passed for the wrong reason.
>
> **A phase-9 bug found on the way in.** `SYS_WRITE` replaced every byte outside
> printable ASCII with a dot, so the ring-3 shell's own backspace and clear had
> been printing dots since they were written. It is cosmetic, which is what made
> it hard to test: the editor's buffer is correct either way, so the obvious
> end-to-end assertion passes with the bug in place. What is left to observe is
> the filter, so filtered bytes are counted.
>
> **A 16550 is not an 8042.** That device holds one byte and the rule is to read
> exactly once; this one holds sixteen and raises one interrupt for the lot, so
> the handler drains until the status register is clear. **The loop is untested
> and known to be**: QEMU re-raises per byte, so a single-read handler passes the
> burst case too. Confirmed by injecting it. The loop stays because the hardware
> the datasheet describes needs it; on this emulator nothing can tell.
>
> **The UART's own loopback is the serial `inject`.** `init` has used it since
> phase 0 to find out whether there is a chip at all, and it raises a real IRQ4
> -- checked rather than assumed, because the plan had a weaker fallback ready.
>
> **`-serial mon:stdio`**, because the shell now reads that line and plain
> `stdio` gives Ctrl-C to qemu. `Ctrl-A X` quits.
>
> **A hardcoded expectation went stale for the third time.** `pic:` checked its
> mask against a written-down pair; it computes it from what actually came up
> now, which is why it survived a phase that opened a third line. The task-count
> floor learned the same lesson in phase 9 and needed it again here, twice.

Wants: `wait_for_exit` has no deadline, so a bug that stops exits from being
noticed hangs rather than reports. Nothing coalesces the reaper's work, so a
program that spawns in a tight loop can outrun it and hit `NoSlot` while frames
are still coming back. The exit ring is sixteen deep and silently forgets the
seventeenth. And `Placement` is a snapshot now, so a case asserting on a live
process tree is no longer possible to write.
