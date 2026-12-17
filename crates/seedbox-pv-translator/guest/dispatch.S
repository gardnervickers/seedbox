/* The only reserved register in generated code is X16, the control page.
 * X17 carries a successor at transfers. The destination restores it.
 * Offset assertions below keep the kernel's recovery points exact. */
#include "dynamic.h"
.section .text.entry, "ax"
.global _start
_start:
.macro save
    stp x9, x10, [x16, #72]
    stp x11, x12, [x16, #88]
    stp x13, x14, [x16, #104]
    str x17, [x16, #SB_PC]
    mrs x9, nzcv
    str x9, [x16, #SB_NZCV]
.endm
    save
    ldr w9, [x16, #SB_CREDITS]
    subs w9, w9, #1
    b.eq pay
    str w9, [x16, #SB_CREDITS]
.if (. - _start) != SB_PAID
.error "debit point"
.endif
    mov w9, #SB_WORDS
    str w9, [x16, #SB_REMAINING]
    b lookup

.org SB_RESUME
resume:
    save
    b lookup

.org SB_LOOKUP
lookup:
    eor x9, x17, x17, lsr #14
    ubfx x9, x9, #2, #14
    add x10, x16, #SB_INDEX
    add x10, x10, x9, lsl #2
    ldar w9, [x10]
    mov w14, #SB_CHAIN
probe:
    cbz w9, miss
    add x9, x16, x9
    ldp x10, x11, [x9]
    cmp x10, x17
    b.ne collision
    ldrb w12, [x9, #SB_ALLOWANCE]
    ldr w13, [x16, #SB_REMAINING]
    cmp w12, w13
    b.ne collision
    ldr x12, [x16, #SB_GENERATION]
    cmp x11, x12
    b.ne miss
    /* Never read past the last instruction or across a page boundary. */
    ldrb w11, [x9, #SB_COUNT]
    ldrh w12, [x9, #SB_SOURCE]
    add x12, x9, x12
    cmp w11, #2
    b.lo odd
two:
    ldr x13, [x10], #8
    ldr x14, [x12], #8
    cmp x13, x14
    b.ne miss
    sub w11, w11, #2
    cmp w11, #2
    b.hs two
odd:
    cbz w11, hit
    ldr w13, [x10]
    ldr w14, [x12]
    cmp w13, w14
    b.ne miss
hit:
    ldr x10, [x16, #SB_HITS]
    add x10, x10, #1
    str x10, [x16, #SB_HITS]
    add x17, x9, #SB_CODE
    ldr x9, [x16, #SB_NZCV]
    msr nzcv, x9
    ldp x13, x14, [x16, #104]
    ldp x11, x12, [x16, #88]
    ldp x9, x10, [x16, #72]
    br x17
collision:
    subs w14, w14, #1
    b.eq miss
    ldr w9, [x9, #SB_NEXT]
    b probe

.org SB_PAY_GATE
pay:
    brk #SB_PAY
miss:
    brk #SB_MISS
    svc #0
publish:
    brk #SB_PUBLISH
    brk #SB_SPECIAL

.org SB_COMPILE
    bl compile
    b publish

/* Freestanding compiler built without SIMD. All accesses here are to
 * compiler scratch on the private stack or in the control page. */
.global memcpy
memcpy:
    mov x3, x0
    cbz x2, 2f
1:
    ldrb w4, [x1], #1
    strb w4, [x3], #1
    subs x2, x2, #1
    b.ne 1b
2:  ret
.global memset
memset:
    mov x3, x0
    cbz x2, 2f
1:
    strb w1, [x3], #1
    subs x2, x2, #1
    b.ne 1b
2:  ret
.section .note.GNU-stack,"",%progbits
