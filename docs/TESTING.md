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
just test             # the self-tests; exits 0 or non-zero
just test-pit         # the same suite on the 8259 + 8254 fallback
just debug            # halted at reset, gdb stub on :1234
just gdb              # attach to the above with kernel symbols
just sym <addr>...    # resolve backtrace addresses to file and line
```

Quit with the `shutdown` command, with `Ctrl-A X` in the terminal, or by closing
the QEMU window. A triple fault closes QEMU too, except under `just debug`, where
`-no-shutdown` leaves the machine stopped for inspection.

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

Since phase 5, `-d int` also logs every timer interrupt, which is a lot — but
three shapes in it are worth recognising. No timer entries at all means the LVT
is masked or the APIC was never enabled. Exactly one means the end-of-interrupt
is missing, so the in-service bit is still set and the APIC will not deliver
another. A storm means the calibration returned nonsense and the initial count
is near zero.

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

## The self-tests

```sh
$ just test
  [ ok ] #BP: int3 is taken and returns
  [ ok ] entry: all registers survive an interrupt
  [ ok ] #PF: cr2 and error code decode
  [ ok ] #GP: non-canonical write
  [ ok ] frames: alloc and free flip is_free
  [ ok ] frames: a round trip leaks nothing
  [ ok ] frames: allocations come back zeroed
  [ ok ] frames: allocations are writable
  [ ok ] frames: 1024 allocations are distinct
  [ ok ] frames: nothing reserved is handed out
  [ ok ] paging: each section kept its permissions
  [ ok ] paging: no page of the image is both writable and executable
  [ ok ] paging: the image translates to its physical base
  [ ok ] paging: the stack sits above an unmapped guard page
  [ ok ] paging: the direct map translates to itself
  [ ok ] paging: the identity map is gone
  [ ok ] paging: the image alias in the direct map is read-only
  [ ok ] paging: map, write, unmap, fault
  [ ok ] paging: splitting 2 MiB keeps the neighbours
  [ ok ] paging: the framebuffer is write-combining
  [ ok ] frames: the bootloader's memory came back
  [ ok ] heap: a box round trips
  [ ok ] heap: a vec survives reallocation
  [ ok ] heap: alignment is honoured
  [ ok ] heap: allocations do not overlap
  [ ok ] heap: exhaustion returns null
  [ ok ] heap: freed memory is reused
  [ ok ] heap: coalescing merges neighbours
  [ ok ] paging: unmapping frees the page tables
  [ ok ] frames: the handoff came back
  [ ok ] interrupts: IF is set
  [ ok ] sync: an irq lock restores the flag it found
  [ ok ] acpi: the tables checksum
  [ ok ] apic: the local apic is enabled and quiet
  [ ok ] pic: the legacy controller is where it should be
  [ ok ] timer: the tick advances
  [ ok ] timer: uptime is monotonic
  [ ok ] timer: sleep waits at least as long as asked
  [ ok ] interrupts: nothing stray arrived
  [ ok ] sched: a spawned task runs
  [ ok ] sched: a new task starts interruptible
  [ ok ] sched: yielding alternates
  [ ok ] sched: preemption happens without yielding
  [ ok ] sched: tasks have separate stacks
  [ ok ] sched: task stacks sit above guard pages
  [ ok ] sched: callee-saved registers survive a switch
  [ ok ] sched: a lock holder is not preempted
  [ ok ] sched: exited tasks are not scheduled
  [ ok ] console: the back buffer matches the screen
  [ .. ] #DF: stack overflow lands on IST1
  [ ok ] #DF: stack overflow lands on IST1

  50 passed, 0 failed
  PASS
$ echo $?
0
```

Since phase 5 every one of these runs with interrupts on: `enable_interrupts`
is called before `selftest::run` and after `report::boot`, so the report
survives even if the `sti` is what kills the machine, and the suite then acts as
the regression test for the whole phase.

## Testing the fallback

```sh
just test-pit
```

Runs the identical suite with `-machine q35,acpi=off`. OVMF still boots and
still publishes an RSDP, but there is no MADT behind it — so the kernel finds no
local APIC description and takes the 8259 + 8254 path. That is the *real*
fallback, in the same binary, rather than a `#[cfg]` arm that would stop
compiling three phases from now with nothing to notice.

Both have to pass. A green `just test` with a broken fallback is precisely what
the fallback exists to prevent, and this is not hypothetical: the first
`test-pit` run page-faulted with `cr2 0x390`, because the calibration read the
APIC's timer register unconditionally and on that path it was never mapped.

Note the two share `build/esp/xnuil/kernel.elf` and cannot run concurrently.

The first five `paging:` cases were written one commit *before* the kernel built
an address space of its own, so they ran against the bootloader's tables first.
That is worth copying: they tested the walker against tables somebody else
wrote, and then became regression tests for the switch — a mapping that quietly
changed meaning when the kernel took over would have turned one of them red.

The kernel is built with `--features selftest`, which swaps the boot report's
tail for the fault tests, and reports through QEMU's debug-exit device
(`-device isa-debug-exit,iobase=0xf4,iosize=0x04`). A write to port `0xf4` makes
QEMU exit with `(value << 1) | 1`, so `0x10` becomes status 33 and `just test`
maps that back to a shell 0.

Four things about this are easy to get wrong and worth knowing:

- **`timeout` plus `-serial stdio` stops QEMU dead on an interactive terminal.**
  `timeout` runs its child in a *new process group*, so from a shell prompt QEMU
  lands in a background process group. `-serial stdio` then calls `tcsetattr()`
  to put the terminal in raw mode, and a background process group doing that
  gets **SIGTTOU**, which stops the process before it executes a single
  instruction. The symptom is a run that prints nothing at all -- not even
  OVMF's own `BdsDxe:` lines -- and then dies at the timeout. It only shows up
  interactively; redirect stdin anywhere and it vanishes, which makes it easy to
  ship. `just test` therefore runs QEMU with `< /dev/null`; a test has no
  business reading the keyboard. To see it for yourself:

  ```sh
  $ ps -o pid,pgid,tpgid,stat,wchan:16 -C qemu-system-x86_64
      PID    PGID   TPGID STAT WCHAN
    67925   67924   67898 Tl   do_signal_stop     # T = stopped, PGID != TPGID
  ```

  `timeout --foreground` also fixes it, but leaves QEMU raw-moding your terminal
  for the length of the test, which is worse if the run has to be killed.

- **`-no-shutdown` swallows the debug-exit device.** It makes QEMU pause on a
  guest shutdown request instead of exiting, so the tests all pass and the run
  then hangs until the timeout kills it. `just test` therefore uses
  `qemu_test`, which is the shared command *without* that flag. Only `just debug`
  has it, so that a triple fault stays on screen.
- **The exit status is always odd**, because of the `| 1`. Status 0 is not
  reachable from the guest, which is why the recipe translates rather than
  passing it through.
- **A triple fault exits 0** under `-no-reboot`, and the recipe treats any
  unexpected status as a failure. That is what makes the `#DF` test meaningful:
  set the `#DF` IST index to 0 in `kernel/src/arch/x86_64/idt.rs` and the run
  goes from `PASS` to `FAIL: qemu exited 0`, because without a known-good stack
  to switch to the double fault becomes a triple fault.

## Writing a test that can actually fail

The reservation test is worth copying the shape of, and worth knowing why its
first version was worthless.

It started out allocating a thousand frames and checking none of them landed
inside the bitmap or the kernel image. That passes whether or not the
reservations exist: allocation starts at 1 MiB, the bitmap lives at 24 MiB, and
a thousand frames only covers 4 MiB, so the batch never came close. Deleting the
bitmap's own reservation left all eleven tests green.

The fix was to stop sampling and ask the invariant directly -- walk every frame
in each reserved range and assert `is_free` is false. Now removing either
reservation fails immediately and says which frame and which range:

```
$ just test
       the bitmap itself: Frame(0x0000000001780000) is free but must not be
  [FAIL] frames: nothing reserved is handed out
  10 passed, 1 failed
```

Whenever a test is added here, delete the code it covers and confirm it goes
red. A test that has never failed has not been tested.

The phase 3 cases were each checked this way, and one of them is worth
repeating because the bug is so easy to write. Delete the `invlpg` from
`AddressSpace::unmap` and `paging: map, write, unmap, fault` reports:

```
       wrote=true aliased=true returned=true gone=true fault=false
  [FAIL] paging: map, write, unmap, fault
```

Everything up to the last step passes. The entry really was cleared, and
`translate` really does say the page is gone — the stale TLB entry is simply
still answering. Only touching the address catches it.

## Testing a scheduler

The trap is a case that passes because nothing switched. Every phase 6 case is
built around an observable that requires the switch to have happened:
`sched: yielding alternates` checks the log *alternates* rather than merely
fills, because a `yield_now` that does nothing still fills it with one id
repeated; `sched: preemption happens without yielding` has neither side yield,
so if preemption is broken nobody makes progress and only the deadline saves the
run.

Every wait is bounded by `rdtsc` and never by ticks. If the timer is the broken
thing then ticks stop too, and a tick-based deadline hangs instead of failing --
which the harness can only report as "the kernel never reported".

Removing the `sched::preempt()` arm from `trap::dispatch` turns exactly
`sched: preemption happens without yielding` red and leaves every cooperative
case green. That is the line between a cooperative scheduler and a preemptive
one, and it should be visible in the results rather than inferred.

## When injecting a bug finds a different one

Phase 6's `sched: a new task starts interruptible` exists to catch a task
entered with `IF` clear -- which is never preempted, while every cooperative
case stays green. Checking that it could fail meant building tasks with `IF`
clear on purpose, and the suite hung instead of failing.

The cause was not the injected bug. The idle task watched the tick advance and
called `hlt` with interrupts disabled, which is not a wait but a stop, and
nothing could wake it. Idle now checks both conditions, and the same injection
names the case in half a minute.

Worth remembering as a habit rather than an anecdote: an injected fault that
produces the *wrong* failure has found a second bug, and the second one is
usually the more interesting.

Phase 5's cases were checked the same way. An unconditional `sti` in the
`IrqSpinLock` guard turns `sync: an irq lock restores the flag it found` red on
its second half — the half that takes the lock with interrupts *already* off and
requires them still off afterwards.

Deleting the tick handler's end-of-interrupt turns `timer: the tick advances`
and `timer: sleep waits at least as long as asked` red. That one is worth doing
once, because of what it looked like before `sleep` stopped halting: exactly one
timer interrupt is ever delivered, the in-service bit stays set, and a `sleep`
that `hlt`s waits for something that is never coming. The suite died at
`timeout 120` and reported "the kernel never reported", which says nothing about
what went wrong. With `sleep` spinning it fails in half a minute and names both
cases.

The others: mapping the kernel image `PRESENT|WRITABLE` in the bootloader turns
two permission cases red and names the pages; extending the stack mapping one
page down turns the guard case red; skipping the reclaim turns `frames: the
bootloader's memory came back` red; skipping `reclaim_handoff` turns `frames:
the handoff came back` red.

## A test that passed no matter what

Phase 4's back-buffer case is the second one in this file worth keeping as a
warning, and it failed differently from the reservation test above: not by
sampling the wrong place, but by checking after the one operation that makes the
answer true.

The first version scrolled the console and then compared the RAM copy against
the screen. But `scroll` rebuilds the screen *from* the back buffer, so the two
agree afterwards whatever happened before. Deleting the write-through from
`draw_glyph` entirely — the exact bug the test exists for — left it green,
because the only thing being compared was the output of the blit.

It now scrolls to reach a known-good state, checks *that*, then draws with
`print!` so nothing scrolls again, and compares. Deleting the write-through now
says:

```
       after drawing, back_buffer_agrees() = Some(false)
  [FAIL] console: the back buffer matches the screen
```

The lesson generalises: if a test's setup includes the operation that
synchronises the two things being compared, it is checking that operation and
nothing else. Ask what you would have to break for it to fail, and then break
that.

The heap cases were checked the same way. Removing both merge branches from the
free list turns `heap: coalescing merges neighbours` red and leaves `heap: freed
memory is reused` green — which is the point of having both. Making `dealloc` a
no-op turns both red. Skipping the page-table unwind in `unmap` turns `paging:
unmapping frees the page tables` red.

## Pressing a key without a keyboard

There is no way into `just test` from outside. It runs `-display none`, there is
no QMP socket and no `-monitor`, and stdin is `< /dev/null` on purpose -- see the
SIGTTOU note above, which is what happens if you give QEMU a terminal it can put
into raw mode while `timeout` has it in a background process group.

So the keyboard cases press keys from inside the guest. 8042 command `0xd2`
writes the next byte sent to `0x60` into the controller's *output* buffer, as
though the keyboard had produced it -- IRQ1 and all:

```rust
unsafe { ps2::inject(0x1e) };   // 'a' pressed
unsafe { ps2::inject(0x9e) };   // 'a' released
```

What that exercises is the real controller raising a real interrupt into the
real handler, ring and decoder task. It is not a synthetic push into the queue,
which is the version that would pass with the interrupt controller unprogrammed.

`ps2::inject` is behind `--features selftest`. A kernel that can forge its own
input is a kernel carrying a keylogger's worth of machinery for no reason.

The decoder itself is tested as a pure function -- `Decoder::new()` and `feed()`
over a table of cases -- because pressing forty keys through an interrupt apiece
would test the same wire forty times and the table no better.

## When the injected bug stops the machine

Phase 8's missing-end-of-interrupt injection is the sharpest instance so far of
"an injected fault that produces the wrong failure has found a second bug".

Deleting the keyboard's EOI should turn `keyboard: an injected scancode becomes
a key` red. It timed the whole suite out instead, with `the kernel never
reported` -- and the last line printed was the case *before* the one expected to
fail, which is the least informative place to stop.

The chain: the keyboard's vector `0x21` and the timer's `0x20` sit in the same
APIC priority class, so an in-service bit that is never cleared stops the timer
as well. `idle` then halts, because it halts whenever the tick has advanced and
interrupts are on -- and after the timer dies that is still true exactly once.
That once is a `hlt` waiting for an interrupt that cannot arrive.

Confirmed by injecting *both*: with idle's `hlt` removed as well, the same
missing EOI produced four named failures naming the keyboard, the tick, `sleep`
and preemption. So idle now also declines to halt while anything is in service,
and the single injection reports properly:

```
  [FAIL] keyboard: an injected scancode becomes a key
  [FAIL] timer: the tick advances
  [FAIL] timer: sleep waits at least as long as asked
  [FAIL] sched: preemption happens without yielding
  64 passed, 4 failed
```

Which is the same lesson phase 5 learned about `sleep` and phase 6 learned about
`idle`, arriving for a third time through a device neither of them had: **if the
kernel can halt while the thing that would wake it is broken, a test failure
becomes a timeout, and a timeout says nothing.**

## Testing something that has to be asleep

`sched: a blocked task is not scheduled` is the phase 8 case worth copying the
shape of, because the obvious version cannot fail.

Checking that a blocked task makes no progress passes for a task that merely has
nothing to do -- and "nothing to do" is exactly what a yield loop looks like from
outside. Both spend their turns; only one of them costs anything.

So it asserts the *state*: `for_each` reports `Blocked`, and the counter the task
would bump is still zero after fifty yields. Replace `wait_until` with a
`yield_now` loop and the counter half still passes while the state half goes red,
which is the distinction the test exists to draw.

## The trap that made every green run meaningless

`just test` builds the kernel, copies it to the ESP, and boots it. The recipe
set `-uo pipefail` and **not** `-e`, so when that build failed nothing stopped:
the `cp` copied the *previous* binary, qemu booted it, the suite ran, and the
recipe printed PASS.

Found in phase 9 by injecting a deliberate syntax error into a parser and
watching 74 tests pass. Every green run before that fix was evidence about
whatever last compiled, not about the working tree.

The fix is `|| exit 1` on the build and not `set -e`, and the distinction is
worth keeping: the qemu line below it exits non-zero *on purpose* -- 33 for
pass, 35 for a failed case, 124 for a timeout -- and the recipe reads `$?` to
interpret it. `set -e` would abort before it could, turning every ordinary
failure into an uninterpreted one.

Worth checking after any edit to those recipes: put a `@@@` in a `.rs` file and
confirm `just test` stops with the compiler's message rather than a green suite.

## Typing at the shell from a test

Phase 8 gave the tests a way to press keys with no keyboard -- 8042 command
`0xd2`, which delivers a byte as though the keyboard had sent it. Phase 9 builds
a `type_line` on it, so a case can type a whole command:

```rust
type_line("uptime\n");
wait_for(|| shell::COMMANDS.load(Ordering::Relaxed) > before)
```

One key at a time, because the controller's output buffer holds a single byte
and injecting again before the handler has read it overwrites it. Make codes
only: the decoder produces a key on the press, and the release matters only for
modifiers.

The observable is the awkward part. Everything a shell does goes to the console,
which a test cannot read back — so the assertions are on what a command *did*
rather than what it printed. `shell::COMMANDS` counts lines run;
`uaccess::REFUSED` and `uaccess::FAULTED` count what a syscall decided.

That last pair is what makes the phase's central claim checkable. The same line,
typed at the two prompts:

```
xnuil> peek 0xffffffff80000000
  0xffffffff80000000: 0x000bebe9006a006a  j.j.....

xnuil$ peek 0xffffffff80000000
  0xffffffff80000000: not readable from here
```

In ring 0 it walks the page tables and neither counter moves. In ring 3 it is
`SYS_PEEK`, `validate` refuses a kernel address by arithmetic, and `REFUSED`
moves — which is the assertion, because the difference in the output is
something only a person can see.

The end-to-end shell cases run **last** in the suite. `xsh` blocks on the
keyboard forever once it has run a line, so it is a task that never exits, and
`sched: exited tasks are not scheduled` computes a floor for how many of those
there should be. Running them earlier fails that case for a reason unrelated to
what it tests.

## Testing an editor without a screen

The line editor is a pure function of keys and a `Host`, and the self-tests hand
it a `Host` that writes into a buffer. No keyboard, no console, no task.

That matters because none of an editor's failures fault. Backspace at column
zero, insert at the end of a full buffer, delete with nothing to the right, caps
lock inverted by shift — every one of them produces a line that is merely
*wrong*, which is a thing to assert on rather than to look at. The cases are a
table:

```rust
("backspace at the start does nothing", &[Key::Home, Key::Backspace], "echo hi"),
("ctrl-w kills a word",                 &[Key::Char('\x17')],         "echo "),
```

Removing the shift in `insert` — so a mid-line character overwrites instead of
inserting — turns exactly the two cases that type at the front red and leaves
the rest green.

The same trick covers `help`: the case runs every command the help table lists
and fails if the dispatcher answers "not a command", then runs one that is *not*
listed so the check cannot pass vacuously. A shell's help is wrong when it is
written twice, and this is what stops it being written twice.

## The frame count is the only honest answer

Phase 10's cases nearly all end the same way: take `memory::stats().free`, do the
thing, take it again. A leak is a shortfall and a double free is a panic in the
allocator, so one subtraction covers both directions and neither can be argued
with.

```rust
let before = memory::stats().free;
let first = shell::run_program_by_name("xnuil-init");
let second = shell::run_program_by_name("xnuil-init");
wait_for(|| memory::stats().free == before)
```

The `wait_for` is not decoration. `run_program_by_name` returns when the exit has
been *collected*, and the reaper is a separate task that may not have run yet --
so the count comes back a moment later. Yielding until it does means a reaper
that never wakes fails on a deadline instead of hanging.

Interactively it is the same check by hand, and it is worth doing once:

```
xnuil> mem
  frames    130757 total, 124729 free, 6028 used (23.5 MiB)
xnuil> run xnuil-init
  ...
xnuil-init: killed by a fault
xnuil> mem
  frames    130757 total, 124729 free, 6028 used (23.5 MiB)
```

## Typing at the shell over serial

Since phase 10 the recipes use `-serial mon:stdio`, so the shell can be driven
from a pipe. That makes an end-to-end check a shell script:

```sh
(sleep 16; printf 'mem\n'; sleep 3; printf 'run xnuil-init\n'; sleep 4;
 printf 'mem\n'; sleep 3) | just run-headless
```

The sleeps are because the shell does not exist until the machine has booted,
which under TCG is about fifteen seconds. Input sent earlier is read by nothing.

`mon:stdio` also means **Ctrl-C reaches the guest** rather than killing QEMU, so
`^C` abandons a line the way it does on the framebuffer. Quit with `Ctrl-A X`.

## A test that cannot fail because the bug is cosmetic

Phase 10 opened by fixing a phase-9 bug: `SYS_WRITE` replaced every byte outside
printable ASCII with a dot, so the ring-3 shell's backspace printed `. .`.

The obvious end-to-end case does not catch it. `Editor::feed(Key::Backspace)`
removes the character from the buffer whatever the host prints, so the command
line is correct, the command runs, and every assertion about *what happened*
passes. I injected the old filter and watched the ring-3 case stay green.

What was left to observe was the filter itself, so filtered bytes are counted and
the case asserts the count did not move. The general shape: **when a bug only
affects what is displayed, the assertion has to be on the thing doing the
displaying**, because the outcome is identical either way.

## Injecting into a UART

`ps2::inject` presses a key with 8042 command `0xd2`. The serial equivalent is
the UART's own loopback mode -- `MCR` bit 4 wires the transmitter to the
receiver, which is the same trick `SerialPort::init` has used since phase 0 to
find out whether there is a chip at all.

It raises a real IRQ4, which was worth checking rather than assuming: the plan
had a weaker fallback ready (a push straight into the byte ring, skipping the
interrupt path) in case QEMU's 16550 did not.

**One thing it cannot test.** A 16550 holds sixteen bytes and raises one
interrupt for the lot, so the handler drains until the status register is clear.
QEMU re-raises per byte, so a handler that reads exactly once passes the burst
case too -- confirmed by injecting it. The loop is there because the datasheet
says so, and on this emulator nothing can tell the difference. Recorded rather
than papered over.

## Reading a backtrace

Faults and panics print frame addresses, not symbols — resolving them in-kernel
would mean embedding a symbol table in the image. Pass them to `just sym`:

```sh
$ just sym 0xffffffff800016c2 0xffffffff800016d0 0xffffffff80000cb9
core::ptr::read_volatile::<u64> at .../core/src/ptr/mod.rs:2084
xnuil::fault_depth_three::middle at kernel/src/main.rs:96
xnuil::fault_depth_three at kernel/src/main.rs:98
```

The walk needs `-C force-frame-pointers=yes`, which `.cargo/config.toml` already
sets. It refuses to follow a frame pointer that is not 8-aligned, not inside a
registered stack, or not moving upwards — a backtrace that faults while
reporting a fault produces a double fault and no output at all.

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
