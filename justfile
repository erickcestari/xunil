# xnuil build and run recipes.
#
# `just` with no arguments builds everything, stages an ESP and boots it under
# OVMF. Nothing here needs root, and nothing needs a tool beyond cargo, qemu and
# (for `img`) dosfstools.

set shell := ["bash", "-euo", "pipefail", "-c"]

ovmf_code  := "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
ovmf_vars  := "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

kernel_target := "x86_64-unknown-none"
host_target   := "x86_64-unknown-linux-gnu"
boot_target   := "x86_64-unknown-uefi"
kernel_elf    := "target/" + kernel_target + "/release/xnuil"
boot_efi      := "target/" + boot_target + "/release/xnuil-boot.efi"
init_elf      := "target/" + kernel_target + "/release/xnuil-init"
xsh_elf       := "target/" + kernel_target + "/release/xsh"
hello_elf     := "target/" + kernel_target + "/release/hello-server"
initrd        := "build/initrd.tar"

# The ring-3 program is built for the same target as the kernel, which is the
# problem: `.cargo/config.toml` puts `-Tkernel/linker.ld` on everything built
# for it, so an ordinary `cargo build` links a user program into the kernel's
# higher half and succeeds. Cargo takes exactly one source of extra flags,
# first match wins, and RUSTFLAGS outranks `target.<triple>.rustflags` -- so
# this replaces the list rather than adding to it, and has to re-state anything
# still wanted. `relocation-model=static` is the one that bites if forgotten:
# without it the program links as ET_DYN and the loader rejects it, correctly
# and confusingly.
user_rustflags := "-C relocation-model=static" \
    + " -C force-frame-pointers=yes" \
    + " -C link-arg=-Tuser/linker.ld" \
    + " -C link-arg=-znoexecstack"

# `mon:stdio` rather than `stdio`, since phase 10: with plain `stdio` qemu takes
# Ctrl-C for itself, and the shell now reads that line -- so `^C` at the prompt
# would kill the machine instead of abandoning the line. Quit with `Ctrl-A X`,
# which docs/TESTING.md already documents as the way out.
#
# The ESP is handed to QEMU as a directory. Its vvfat driver presents it to the
# firmware as a FAT volume, which is why no mkfs.fat is needed to iterate.
#
# Every frame the card sends or receives goes to `build/net.pcap`, for Wireshark.
# The empty `romfile` leaves out the card's network boot code, so the firmware
# does not try to boot from it.
#
# Everything except the machine model, which `test-pit` varies.
qemu_flags := "" \
    + " -cpu qemu64,+rdrand" \
    + " -device e1000,netdev=net0,romfile=" \
    + " -object filter-dump,id=dump0,netdev=net0,file=build/net.pcap" \
    + " -no-reboot" \
    + " -drive if=pflash,unit=0,format=raw,readonly=on,file=" + ovmf_code \
    + " -drive if=pflash,unit=1,format=raw,file=build/OVMF_VARS.fd" \
    + " -drive format=raw,file=fat:rw:build/esp" \
    + " -device isa-debug-exit,iobase=0xf4,iosize=0x04" \
    + " -serial mon:stdio"

qemu_base := "qemu-system-x86_64 -machine q35" + qemu_flags

# QEMU with its ACPI tables switched off. OVMF still boots and still publishes
# an RSDP, but there is no MADT behind it -- so the kernel finds no local APIC
# description and takes the 8259 + 8254 path. The real fallback, in the same
# binary, rather than a compile-time arm that would rot untested.
qemu_pit := "qemu-system-x86_64 -machine q35,acpi=off" + qemu_flags + net_plain + " -display none"

# Port 7777 of this computer, and only from this computer, leads to the server
# inside xnuil.
port := "7777"
net_server := " -netdev user,id=net0,hostfwd=tcp:127.0.0.1:" + port + "-:7777"
qemu := qemu_base + net_server

# The test run must NOT: -no-shutdown makes QEMU pause on a guest shutdown
# request rather than exit, and that swallows the debug-exit device -- the
# tests all pass and the run then hangs until the timeout kills it.
# It gets no port, so that it can run at the same time as another QEMU.
net_plain := " -netdev user,id=net0"
qemu_test := qemu_base + net_plain + " -display none"

default: run

# Build the UEFI bootloader (PE/COFF).
boot:
    cargo build -p xnuil-boot --release --target {{boot_target}}

# Build the kernel (higher-half ELF).
kernel:
    cargo build -p xnuil --release

# Build the ring-3 program. See `user_rustflags` for why this is not just
# `cargo build -p xnuil-init`.
user:
    RUSTFLAGS="{{user_rustflags}}" cargo build -p xnuil-init --release --target {{kernel_target}}

build: boot kernel user

# Pack the ring-3 programs into a ustar archive.
#
# `--transform` strips the directories so members are named `init` and `xsh`
# rather than by where cargo happened to put them -- the kernel looks them up by
# name and should not know about `target/`.
#
# Deterministic on purpose: the same binaries produce the same archive, so a
# rebuild that changes nothing changes nothing on the ESP.
initrd: user
    mkdir -p build
    tar --format=ustar --owner=0 --group=0 --numeric-owner --mtime=@0 \
        --transform='s|.*/||' -cf {{initrd}} {{init_elf}} {{xsh_elf}} {{hello_elf}}

# Stage the EFI system partition and a writable copy of the OVMF variable store.
esp: build initrd
    mkdir -p build/esp/EFI/BOOT build/esp/xnuil
    cp {{boot_efi}}   build/esp/EFI/BOOT/BOOTX64.EFI
    cp {{kernel_elf}} build/esp/xnuil/kernel.elf
    cp {{initrd}}     build/esp/xnuil/initrd.tar
    test -f build/OVMF_VARS.fd || cp {{ovmf_vars}} build/OVMF_VARS.fd

# Boot under software emulation. Slower than KVM, but `-d` tracing works here.
run mem="512M": esp
    {{qemu}} -m {{mem}}

# Boot with hardware virtualisation.
run-kvm mem="512M": esp
    {{qemu}} -m {{mem}} -enable-kvm -cpu host

# Boot headless, for when you only want the serial log.
run-headless mem="512M": esp
    {{qemu}} -m {{mem}} -display none

# Boot halted with a gdb stub on :1234, logging interrupts and resets.
# Always software-emulated: KVM cannot produce these traces.
# With -no-shutdown a triple fault leaves the machine stopped for inspection. So
# does the `shutdown` command, which closes QEMU everywhere else.
debug mem="512M": esp
    mkdir -p build
    {{qemu}} -m {{mem}} -no-shutdown -s -S -d int,guest_errors,cpu_reset -D build/qemu.log

# The kernel reports through QEMU's debug-exit device, which can only produce
# odd exit statuses: (code << 1) | 1, so 0x10 becomes 33.
#
# Run the kernel self-tests headless and exit with a real status.
test mem="512M": boot initrd
    #!/usr/bin/env bash
    set -uo pipefail
    # `|| exit 1`, and not `set -e`: the qemu line below exits non-zero on
    # purpose and its status is read into `$?`, so `-e` would abort before the
    # recipe could interpret it. Without either, a kernel that fails to compile
    # leaves the *previous* binary on the ESP and the suite runs it -- and
    # reports PASS for code that does not build.
    cargo build -p xnuil --release --features selftest || exit 1
    mkdir -p build/esp/EFI/BOOT build/esp/xnuil
    cp {{boot_efi}}   build/esp/EFI/BOOT/BOOTX64.EFI
    cp {{kernel_elf}} build/esp/xnuil/kernel.elf
    cp {{initrd}}     build/esp/xnuil/initrd.tar
    test -f build/OVMF_VARS.fd || cp {{ovmf_vars}} build/OVMF_VARS.fd
    # stdin is /dev/null on purpose. `timeout` runs its child in a NEW process
    # group, so from an interactive shell qemu ends up in a background group;
    # `-serial stdio` then calls tcsetattr() to raw-mode the terminal, which
    # from a background group raises SIGTTOU and STOPS qemu before it executes
    # anything. The run produces no output at all and dies at the timeout.
    # A test run has no business reading the keyboard anyway.
    timeout 120 {{qemu_test}} -m {{mem}} < /dev/null
    status=$?
    case $status in
      33) echo "PASS"; exit 0 ;;
      35) echo "FAIL: a test reported failure"; exit 1 ;;
      124) echo "FAIL: timed out, the kernel never reported"; exit 1 ;;
      *)  echo "FAIL: qemu exited $status"; exit 1 ;;
    esac

# The same suite, driven onto the PIT fallback. Both have to pass: a green
# `just test` with a broken fallback is exactly what the fallback exists to
# prevent, and it is the path a machine in the field takes when the APIC is the
# thing that is wrong.
test-pit mem="512M": boot initrd
    #!/usr/bin/env bash
    set -uo pipefail
    # `|| exit 1`, and not `set -e`: the qemu line below exits non-zero on
    # purpose and its status is read into `$?`, so `-e` would abort before the
    # recipe could interpret it. Without either, a kernel that fails to compile
    # leaves the *previous* binary on the ESP and the suite runs it -- and
    # reports PASS for code that does not build.
    cargo build -p xnuil --release --features selftest || exit 1
    mkdir -p build/esp/EFI/BOOT build/esp/xnuil
    cp {{boot_efi}}   build/esp/EFI/BOOT/BOOTX64.EFI
    cp {{kernel_elf}} build/esp/xnuil/kernel.elf
    cp {{initrd}}     build/esp/xnuil/initrd.tar
    test -f build/OVMF_VARS.fd || cp {{ovmf_vars}} build/OVMF_VARS.fd
    timeout 120 {{qemu_pit}} -m {{mem}} < /dev/null
    status=$?
    case $status in
      33) echo "PASS (pit fallback)"; exit 0 ;;
      35) echo "FAIL: a test reported failure"; exit 1 ;;
      124) echo "FAIL: timed out, the kernel never reported"; exit 1 ;;
      *)  echo "FAIL: qemu exited $status"; exit 1 ;;
    esac

# Boot xnuil, connect to its server from this computer, and check the answer.
test-server mem="512M": esp
    #!/usr/bin/env bash
    set -uo pipefail
    {{qemu_base}} {{net_server}} -display none -m {{mem}} < /dev/null > build/server.log 2>&1 &
    vm=$!
    trap 'kill $vm 2>/dev/null' EXIT
    for _ in $(seq 60); do
        sleep 1
        # Without this, another QEMU on the same port could answer instead.
        kill -0 $vm 2>/dev/null || { echo "FAIL: qemu exited, see build/server.log"; exit 1; }
        answer=$(exec 3<>/dev/tcp/127.0.0.1/{{port}} && echo hello >&3 && timeout 2 head -n1 <&3)
        if [ "$answer" = world ]; then echo "PASS"; exit 0; fi
    done
    echo "FAIL: the server did not answer, see build/server.log"
    exit 1

# Create the TAP interface the network stack runs over. Linux is 10.0.0.1, and
# the stack will be 10.0.0.2. Lasts until `tap-down` or a reboot.
tap-up:
    sudo ip tuntap add dev tap0 mode tap user "$(id -un)"
    sudo ip addr add 10.0.0.1/24 dev tap0
    sudo ip link set tap0 up

tap-down:
    sudo ip tuntap del dev tap0 mode tap

# Run the `net/` example server on Linux. Needs `tap-up` first. `just tap 20`
# loses 20% of the frames in each direction.
tap loss="0":
    cargo run -p xnuil-net --example hello_server --target {{host_target}} -- {{loss}}

# Test the network stack on Linux, without a TAP interface.
test-net:
    cargo test -p xnuil-net --target {{host_target}}

# Resolve a kernel address from a backtrace to a file and line.
sym +addresses:
    addr2line -Cfpe {{kernel_elf}} {{addresses}}

# Attach to a waiting `just debug` with kernel symbols loaded.
gdb:
    gdb -quiet \
        -ex 'target remote :1234' \
        -ex 'symbol-file {{kernel_elf}}' \
        -ex 'break kmain' \
        -ex 'continue'

# Confirm the two images have the shape they are supposed to have.
info: build
    @echo '--- kernel ---'
    readelf -hlW {{kernel_elf}} | grep -E 'Type:|Entry point|LOAD'
    @echo '--- init ---'
    readelf -hlW {{init_elf}} | grep -E 'Type:|Entry point|LOAD'
    @echo '--- xsh ---'
    readelf -hlW {{xsh_elf}} | grep -E 'Type:|Entry point|LOAD'
    @echo '--- bootloader ---'
    objdump -f {{boot_efi}}
    @echo '--- dependencies ---'
    cargo tree --depth 1 -p xnuil -p xnuil-boot --target all

fmt:
    cargo fmt --all

lint:
    cargo clippy --release -p xnuil -- -D warnings
    cargo clippy --release -p xnuil --features selftest -- -D warnings
    cargo clippy --release -p xnuil-elf -- -D warnings
    cargo clippy --release -p xnuil-shell -- -D warnings
    cargo clippy --release -p xnuil-net -- -D warnings
    cargo clippy --release -p xnuil-net --example hello_server --target {{host_target}} -- -D warnings
    RUSTFLAGS="{{user_rustflags}}" cargo clippy --release -p xnuil-init --target {{kernel_target}} -- -D warnings
    cargo clippy --release -p xnuil-boot --target {{boot_target}} -- -D warnings

# A real FAT-formatted disk image, for booting physical hardware.
# Needs dosfstools and mtools; the QEMU path above needs neither.
img: esp
    #!/usr/bin/env bash
    set -euo pipefail
    command -v mkfs.fat >/dev/null || { echo "install dosfstools and mtools first"; exit 1; }
    rm -f build/xnuil.img
    truncate -s 64M build/xnuil.img
    mkfs.fat -F 32 -n XNUIL build/xnuil.img >/dev/null
    mmd  -i build/xnuil.img ::/EFI ::/EFI/BOOT ::/xnuil
    mcopy -i build/xnuil.img build/esp/EFI/BOOT/BOOTX64.EFI ::/EFI/BOOT/
    mcopy -i build/xnuil.img build/esp/xnuil/kernel.elf     ::/xnuil/
    mcopy -i build/xnuil.img build/esp/xnuil/initrd.tar     ::/xnuil/
    @echo 'wrote build/xnuil.img'

clean:
    rm -rf build target
