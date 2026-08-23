/* xnuil kernel image layout.
 *
 * One PT_LOAD per permission class, each page-aligned. That split is not
 * cosmetic: the bootloader reads p_flags off these segments and turns them into
 * page-table permissions, so text stays read-only and executable while
 * everything else is mapped NX. Merging them would silently give up W^X.
 *
 * The base must match KERNEL_VIRTUAL_BASE in the boot_info crate.
 *
 * The __x_start/__x_end pairs are what kernel/src/layout.rs reads back: phase 3
 * rebuilds these mappings from the kernel itself rather than from the ELF
 * program headers, which only the bootloader ever sees. Every one of them is
 * 4 KiB aligned, because a page is the unit permissions come in -- a section
 * that shared a page with the next one would have to take the union of both
 * permission sets, and W^X would quietly stop holding. */

OUTPUT_FORMAT(elf64-x86-64)
ENTRY(kmain)

PHDRS
{
    text   PT_LOAD FLAGS(5); /* R_X */
    rodata PT_LOAD FLAGS(4); /* R__ */
    data   PT_LOAD FLAGS(6); /* RW_ */
}

SECTIONS
{
    . = 0xffffffff80000000;
    __kernel_start = .;

    __text_start = .;
    .text : {
        *(.text .text.*)
    } :text

    . = ALIGN(4K);
    __text_end = .;

    __rodata_start = .;
    .rodata : {
        *(.rodata .rodata.*)
    } :rodata

    /* (start, end, resume) triples, emitted by .pushsection out of the asm!
     * blocks that touch memory the kernel does not trust.
     *
     * Inside the rodata PT_LOAD, not after it. layout::sections() brackets that
     * segment with __rodata_start and __rodata_end, and phase 3 maps exactly
     * that range -- so a table placed outside is a hole in the image mapping,
     * and `paging: no page of the image is both writable and executable` is
     * what would say so, some distance from the cause.
     *
     * KEEP because nothing references these bytes by symbol; without it the
     * linker is entitled to drop the whole section. */
    .exception_table : ALIGN(8) {
        __ex_table_start = .;
        KEEP(*(.exception_table))
        __ex_table_end = .;
    } :rodata

    . = ALIGN(4K);
    __rodata_end = .;

    __data_start = .;
    .data : {
        *(.data .data.*)
        *(.got .got.plt)
    } :data

    .bss : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    } :data

    . = ALIGN(4K);
    __kernel_end = .;
    __data_end = .;

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
        *(.comment)
    }
}
