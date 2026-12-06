/* Tell the linker that we want an x86_64 ELF64 output file */
OUTPUT_FORMAT(elf64-x86-64)

/* Kernel entry point — must match the #[no_mangle] fn name in main.rs */
ENTRY(kernel_main)

/* Define program headers so the bootloader sets correct MMU permissions */
PHDRS
{
    text    PT_LOAD;
    rodata  PT_LOAD;
    data    PT_LOAD;
}

SECTIONS
{
    /* Limine mandates the kernel be placed in the topmost 2GiB */
    . = 0xffffffff80000000;

    /* Kernel image bounds (for the paging manager to map the whole image) */
    __kernel_start = .;

    .text : {
        *(.text .text.*)
    } :text

    /* Align to next page for .rodata */
    . = ALIGN(CONSTANT(MAXPAGESIZE));

    .rodata : {
        *(.rodata .rodata.*)
    } :rodata

    /* Align to next page for .data */
    . = ALIGN(CONSTANT(MAXPAGESIZE));

    .data : {
        *(.data .data.*)

        /* Limine request sections must be kept and placed here */
        KEEP(*(.requests_start_marker))
        KEEP(*(.requests))
        KEEP(*(.requests_end_marker))
    } :data

    /* .bss must be last so we don't bloat the binary with zeros */
    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    /* End of the kernel image (aligned up to a page) */
    __kernel_end = ALIGN(CONSTANT(MAXPAGESIZE));

    /* Discard debug/unwind sections that can cause issues on some hosts */
    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
    }
}
