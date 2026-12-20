/* One entry, then six per iteration. The final untaken B.NE falls through
 * to the first stats syscall on entry 97. Its successor is entry 98. */
#include "dynamic.h"
.macro charges expected
    mov w0, #(SB_STATS & 65535)
    movk w0, #(SB_STATS >> 16), lsl #16
    mov x1, x20
    mov x2, #SB_STATS_BYTES
    mov x8, #167
    svc #0
    cbnz x0, failed
    ldr x9, [x20, #32]
    cmp x9, #\expected
    b.ne failed
.endm
.text
.global _start
_start:
    mov x16, #16
    adr x17, count
    mov x18, #32
    adr x20, stats
    mov x22, #0
    b loop
count:
    add x22, x22, #1
    ret

    // Eight words before a page boundary, then more untaken conditionals
    // than fit in one translation. All belong to the same logical entry.
    .balign 4096
    .skip 4096 - 32
loop:
    .rept 24
    cbz x16, failed
    .endr
    blr x17
    mov x8, #173                   // getppid, supervisor is PID 1
    svc #0
    cmp x0, #1
    b.ne failed
    bl count
    subs x16, x16, #1
    b.ne loop
    cmp x22, x18
    b.ne failed
    charges 0
    charges 1

    ldr x9, [x20, #24]             // report whether the cache turned over
    adr x1, cold
    adr x2, warm
    cmp x9, #0
    csel x1, x1, x2, ne
    mov x0, #1
    mov x2, #13
    mov x8, #64
    svc #0
    mov x0, #0
    b exit
failed:
    mov x0, #1
exit:
    mov x8, #93
    svc #0
    .inst 0
cold: .ascii "DYNAMIC COLD\n"
warm: .ascii "DYNAMIC WARM\n"
.bss
.balign 8
stats: .skip SB_STATS_BYTES
.section .note.GNU-stack,"",%progbits
