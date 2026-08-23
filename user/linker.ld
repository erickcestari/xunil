/* xnuil's first ring-3 program.
 *
 * Same three-PT_LOAD-per-permission-class shape as the kernel's script, and
 * for the same reason: the loader reads p_flags off these and turns them into
 * page-table permissions, so text stays read-only and executable while
 * everything else is mapped NX. Merging them would silently give up W^X for
 * userspace, in the phase that introduced userspace.
 *
 * The base is the difference. This sits in the lower half -- PML4 slots 0..255,
 * which the kernel has left completely unmapped since phase 3 dropped the
 * identity map -- so a user pointer and a kernel pointer are never confusable
 * by accident. 4 MiB rather than 0, so that a null dereference lands in
 * nothing rather than in the program's own first page. */

OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)

PHDRS
{
    text   PT_LOAD FLAGS(5); /* R_X */
    rodata PT_LOAD FLAGS(4); /* R__ */
    data   PT_LOAD FLAGS(6); /* RW_ */
}

SECTIONS
{
    . = 0x400000;

    .text : {
        *(.text.start)
        *(.text .text.*)
    } :text

    . = ALIGN(4K);

    .rodata : {
        *(.rodata .rodata.*)
    } :rodata

    . = ALIGN(4K);

    .data : {
        *(.data .data.*)
        *(.got .got.plt)
    } :data

    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    . = ALIGN(4K);

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
        *(.comment)
    }
}
