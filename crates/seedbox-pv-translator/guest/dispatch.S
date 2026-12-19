/* X16 points at the control page. W18 holds the remaining credits.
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
.endm
    /* No instruction on this path changes NZCV. */
    save
    sub w9, w18, #1
    cbz w9, pay
    mov w18, w9
.if (. - _start) != SB_PAID
.error "debit point"
.endif
paid:
    mov w9, #SB_WORDS
    str w9, [x16, #SB_REMAINING]
    b lookup

/* The linked path paid before reaching this range. Use the usual
 * post-debit recovery rule until SB_REMAINING is published. */
linked:
    mov w9, #SB_WORDS
    str w9, [x16, #SB_REMAINING]
    mov x9, x14
    ldr x11, [x9, #8]
    b generation

.org SB_RESUME
resume:
    save
    ldr x9, [x16, #SB_RESUMES]
    add x9, x9, #1
    str x9, [x16, #SB_RESUMES]
    b lookup

.org SB_LOOKUP
lookup:
    eor x9, x17, x17, lsr #14
    and x9, x9, #((SB_BUCKETS - 1) << 2)
    add x10, x16, #SB_INDEX
    add x10, x10, x9
    ldar w9, [x10]
    mov w14, #SB_CHAIN
probe:
    cbz w9, miss
    add x9, x16, x9
    ldp x10, x11, [x9]
    ldrb w12, [x9, #SB_ALLOWANCE]
    ldr w13, [x16, #SB_REMAINING]
    eor x10, x10, x17
    cbnz x10, collision
    eor w12, w12, w13
    cbnz w12, collision
    ldrb w10, [x9, #SB_FLAGS]
    tbnz w10, #1, hit
generation:
    ldr x12, [x16, #SB_GENERATION]
    eor x11, x11, x12
    cbnz x11, miss
    /* Read the entry address first, even for odd lengths. A truncated
     * mapping faults on this load and Linux reports its address. Peel
     * one leading word so the loop stays within the source page. SB_PC
     * retains the target as X17 advances. */
    ldrb w11, [x9, #SB_COUNT]
    ldrh w12, [x9, #SB_SOURCE]
    add x12, x9, x12
    tbz w11, #0, two
    sub w11, w11, #1
    ldr w13, [x17], #4
    ldr w14, [x12], #4
    eor w13, w13, w14
    cbnz w13, miss
    cbz w11, hit
two:
    tbz w11, #1, four
    ldr x13, [x17], #8
    ldr x14, [x12], #8
    eor x13, x13, x14
    cbnz x13, miss
    sub w11, w11, #2
    cbz w11, hit
four:
    ldp x13, x14, [x17], #16
    ldr x10, [x12, #8]
    eor x14, x14, x10
    ldr x10, [x12], #16
    eor x13, x13, x10
    orr x13, x13, x14
    cbnz x13, miss
    sub w11, w11, #4
    cbnz w11, four
hit:
    add x17, x9, #SB_CODE
    ldp x13, x14, [x16, #104]
    ldp x11, x12, [x16, #88]
    ldp x9, x10, [x16, #72]
    br x17
collision:
    sub w14, w14, #1
    cbz w14, miss
    ldr w9, [x9, #SB_NEXT]
    b probe

.org SB_PAY_GATE
pay:
    brk #SB_PAY
miss:
    brk #SB_MISS
    svc #0
    /* Only the PV fast clock vector returns here. X17 already holds
     * the application successor. A full syscall redispatches in Linux. */
    b fast
publish:
    brk #SB_PUBLISH

/* Indirect branches and forward edges check the full PC before entering
 * the same guard as a direct link. Only a full allowance gets a guard. */
.org SB_FAST
fast:
    stp x14, x15, [x16, #112]
    and x14, x17, #((SB_FAST_SLOTS - 1) << 2)
    add x15, x16, #SB_TARGETS
    add x14, x15, x14, lsl #2
    ldp x15, x14, [x14]
    eor x15, x15, x17
    cbnz x15, slow
    cbz x14, slow
    br x14

/* An inline mismatch has restored the pair and consumed a credit.
 * All application scratch registers stay live until the jump. */
.org SB_RETRY
retry:
    save
    b paid

.org SB_SLOW
slow:
    /* A different hash lets the normal chain resolve a collision in
     * the target table without restaging the full register set. */
    eor x14, x17, x17, lsr #14
    and x14, x14, #((SB_BUCKETS - 1) << 2)
    add x15, x16, #SB_INDEX
    ldr w14, [x15, x14]
    cbz w14, fallback
    add x14, x16, x14
    ldr x15, [x14]
    eor x15, x15, x17
    cbnz x15, fallback
    ldrb w15, [x14, #SB_GUARD_ENTRY]
    cbz w15, fallback
    add x14, x14, x15, lsl #2
    br x14
fallback:
    ldp x14, x15, [x16, #112]
    b _start

/* The short entry supplies the exact header in X14. On exhaustion
 * restore the pair and take the ordinary payment path. Until the jump
 * only the pair and credit change, so X17 still names the target. */
.org SB_VERIFY
verify:
    sub w15, w18, #1
    cbz w15, fallback
    stp x9, x10, [x16, #72]
    stp x11, x12, [x16, #88]
    str x13, [x16, #104]
    str x17, [x16, #SB_PC]
    mov w18, w15
.if (. - verify) != (SB_VERIFIED_PAID - SB_VERIFY)
.error "linked debit point"
.endif
    ldr x15, [x16, #120]
    b linked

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
