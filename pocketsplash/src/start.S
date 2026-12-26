    .section .text.header, "ax"
    .arm
    .balign 4
    .global _start
_start:
    b       .Lentry
    .rept   8
    nop
    .endr

    // The zImage header, so that kexec can load the combined image too.
    // xtask fills in the zeros from the real zImage.
    .word   0x016f2818              // 0x24: magic
    .word   0                       // 0x28: start
    .word   0                       // 0x2c: end
    .word   0x04030201              // 0x30: little endian
    .word   0x45454545              // 0x34: extension magic
    .word   .Ltags - _start         // 0x38: extension table
.Ltags:
    .word   6, 0x5a534c4b           // 0x3c: kernel size tag
    .word   0, 0, 0, 0
    .word   0                       // 0x54: end of the table
    .word   __image_size            // 0x58: offset of the real zImage

.Lentry:
    // The kernel needs r0-r2 as the bootloader set them.
    mov     r4, r0
    mov     r5, r1
    mov     r6, r2
    adr     r7, _start
    ldr     r3, =_start
    cmp     r7, r3
    bne     .Lboot_kernel

    // The MMU and data cache are off, but the instruction cache works alone.
    mov     r0, #0
    mcr     p15, 0, r0, c7, c5, 0   // invalidate the instruction cache
    dsb
    isb
    mrc     p15, 0, r8, c1, c0, 0
    orr     r0, r8, #0x1000
    mcr     p15, 0, r0, c1, c0, 0
    isb

    ldr     sp, =__stack_top
    mov     r0, r7
    mov     r1, r6
    bl      pocketsplash_main

    dsb
    mcr     p15, 0, r8, c1, c0, 0
    mov     r0, #0
    mcr     p15, 0, r0, c7, c5, 0
    dsb
    isb

.Lboot_kernel:
    ldr     r3, =__image_size
    add     r3, r3, r7
    mov     r0, r4
    mov     r1, r5
    mov     r2, r6
    bx      r3
    .ltorg
