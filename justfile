# xnuil build and run recipes.
#
# `just` with no arguments builds everything, stages an ESP and boots it under
# OVMF. Nothing here needs root, and nothing needs a tool beyond cargo, qemu and
# (for `img`) dosfstools.

set shell := ["bash", "-euo", "pipefail", "-c"]

ovmf_code  := "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
ovmf_vars  := "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

kernel_target := "x86_64-unknown-none"
boot_target   := "x86_64-unknown-uefi"
kernel_elf    := "target/" + kernel_target + "/release/xnuil"
boot_efi      := "target/" + boot_target + "/release/xnuil-boot.efi"

# The ESP is handed to QEMU as a directory. Its vvfat driver presents it to the
# firmware as a FAT volume, which is why no mkfs.fat is needed to iterate.
qemu := "qemu-system-x86_64" \
    + " -machine q35" \
    + " -net none" \
    + " -no-reboot -no-shutdown" \
    + " -drive if=pflash,unit=0,format=raw,readonly=on,file=" + ovmf_code \
    + " -drive if=pflash,unit=1,format=raw,file=build/OVMF_VARS.fd" \
    + " -drive format=raw,file=fat:rw:build/esp" \
    + " -serial stdio"

default: run

# Build the UEFI bootloader (PE/COFF).
boot:
    cargo build -p xnuil-boot --release --target {{boot_target}}

# Build the kernel (higher-half ELF).
kernel:
    cargo build -p xnuil --release

build: boot kernel

# Stage the EFI system partition and a writable copy of the OVMF variable store.
esp: build
    mkdir -p build/esp/EFI/BOOT build/esp/xnuil
    cp {{boot_efi}}   build/esp/EFI/BOOT/BOOTX64.EFI
    cp {{kernel_elf}} build/esp/xnuil/kernel.elf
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
debug mem="512M": esp
    mkdir -p build
    {{qemu}} -m {{mem}} -s -S -d int,guest_errors,cpu_reset -D build/qemu.log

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
    @echo '--- bootloader ---'
    objdump -f {{boot_efi}}
    @echo '--- dependencies ---'
    cargo tree --depth 1 -p xnuil -p xnuil-boot --target all

fmt:
    cargo fmt --all

lint:
    cargo clippy --release -p xnuil -- -D warnings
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
    @echo 'wrote build/xnuil.img'

clean:
    rm -rf build target
