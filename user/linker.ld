/* Linker script for the user program (loaded into a user address space). */
OUTPUT_FORMAT(elf64-x86-64)

/* Entry point — must match the #[no_mangle] fn name in main.rs */
ENTRY(_start)

/* Two PT_LOAD segments: text+rodata, and data+bss. */
PHDRS
{
    text    PT_LOAD;
    data    PT_LOAD;
}

SECTIONS
{
    /* Link the user program in the lower half (kernel lives in the higher half). */
    . = 0x400000;

    .text : {
        *(.text .text.*)
    } :text

    . = ALIGN(0x1000);

    .rodata : {
        *(.rodata .rodata.*)
    } :text

    . = ALIGN(0x1000);

    .data : {
        *(.data .data.*)
    } :data

    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    /* Discard debug/unwind sections. */
    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
    }
}
