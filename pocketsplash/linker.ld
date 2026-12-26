ENTRY(_start)

SECTIONS
{
    /* Where aboot loads the kernel on APQ8064. start.S skips the splash
     * when loaded anywhere else. */
    . = 0x80208000;
    __image_start = .;

    .text : {
        KEEP(*(.text.header))
        *(.text .text.*)
    }

    .rodata : ALIGN(8) { *(.rodata .rodata.*) }
    .data : ALIGN(8) { *(.data .data.*) }

    .bss (NOLOAD) : { *(.bss .bss.* COMMON) }
    ASSERT(SIZEOF(.bss) == 0, "start.S does not clear .bss")

    .stack (NOLOAD) : ALIGN(8) {
        . = . + 0x1000;
        __stack_top = .;
    }

    /* xtask appends the zImage here. */
    . = ALIGN(4096);
    __image_size = . - __image_start;

    /DISCARD/ : {
        *(.comment)
        *(.note*)
        *(.ARM.exidx*)
        *(.ARM.extab*)
        *(.ARM.attributes)
    }
}
