// seedbox-bench fixture (measurement only): the return chains of the shadow-stack campaign's bench, imported
// unchanged (vr P1 and P1b were judged on these). ret.c runs one chain per launch.
// Real-DR test of the spill-chain hypothesis: the same call/return loop four ways.
//   A: x0 accumulates through every call (app dependency through x0); x1, x2 never written
//   B: x0 set from a constant register before each call, result folded into x19; x1, x2 never written
//   C: as B, and the leaf writes x1 and x2 with constants (no register carries a value across a return)
//   D: as A, and the leaf writes x1 and x2
    .text
.macro LEAF name, brk
    .balign 16
\name:
    add x0, x0, x21
    eor x0, x0, x0, lsr #3
.if \brk
    mov x1, #1
    mov x2, #2
.endif
    ret
.endm
    LEAF leaf_plain, 0
    LEAF leaf_brk, 1

.macro RUN name, leaf, indep
    .globl \name
    .type \name, %function
    .balign 16
\name:
    stp x29, x30, [sp, #-48]!
    stp x19, x20, [sp, #16]
    stp x21, x22, [sp, #32]
    mov x20, x0
    mov x21, #7
    mov x19, #0
    mov x22, #12345
1:
.rept 8
.if \indep
    mov x0, x22
    bl \leaf
    add x19, x19, x0
.else
    add x0, x0, #1
    bl \leaf
.endif
.endr
    subs x20, x20, #1
    b.ne 1b
.if \indep
    mov x0, x19
.endif
    ldp x19, x20, [sp, #16]
    ldp x21, x22, [sp, #32]
    ldp x29, x30, [sp], #48
    ret
.endm
    RUN run_A, leaf_plain, 0
    RUN run_B, leaf_plain, 1
    RUN run_C, leaf_brk, 1
    RUN run_D, leaf_brk, 0

// fib, plain, and with x1/x2 written in every invocation
.macro FIB name, brk
    .balign 16
\name:
    cmp x0, #2
    b.lt 9f
    stp x29, x30, [sp, #-32]!
    stp x19, x20, [sp, #16]
    mov x19, x0
    sub x0, x0, #1
    bl \name
    mov x20, x0
    sub x0, x19, #2
    bl \name
    add x0, x0, x20
    ldp x19, x20, [sp, #16]
    ldp x29, x30, [sp], #32
9:
.if \brk
    mov x1, #1
    mov x2, #2
.endif
    ret
    .globl run_\name
    .type run_\name, %function
run_\name:
    stp x29, x30, [sp, #-16]!
    bl \name
    ldp x29, x30, [sp], #16
    ret
.endm
    FIB fibA, 0
    FIB fibC, 1

// Random-shape recursion (each node calls each child with probability 1/2): the site a return
// goes back to is not a function of recent branch history.
    .balign 16
walk:
    add x24, x24, #1
    cbz x0, 9f
    stp x29, x30, [sp, #-32]!
    str x19, [sp, #16]
    mov x19, x0
    madd x22, x22, x23, x21
    tbz x22, #33, 1f
    sub x0, x19, #1
    bl walk
1:  madd x22, x22, x23, x21
    tbz x22, #35, 2f
    sub x0, x19, #1
    bl walk
2:  ldr x19, [sp, #16]
    ldp x29, x30, [sp], #32
9:  ret
    .globl run_walk
    .type run_walk, %function
run_walk:
    stp x29, x30, [sp, #-64]!
    stp x19, x20, [sp, #16]
    stp x21, x22, [sp, #32]
    stp x23, x24, [sp, #48]
    mov x20, x0
    mov x21, #7
    mov x22, #12345
    movz x23, #0x7f2d
    movk x23, #0x4c95, lsl #16
    movk x23, #0xf42d, lsl #32
    movk x23, #0x5851, lsl #48
    mov x24, #0
1:  mov x0, #40
    bl walk
    subs x20, x20, #1
    b.ne 1b
    mov x0, x24
    ldp x19, x20, [sp, #16]
    ldp x21, x22, [sp, #32]
    ldp x23, x24, [sp, #48]
    ldp x29, x30, [sp], #64
    ret

// Sparser calls: one call per iteration, then about 30 instructions of work that does not touch x0-x2.
//   E: the result is folded into a separate accumulator (x0 not loop-carried); x1, x2 never written
//   F: the result feeds the next call's argument (x0 loop-carried through the call)
//   G: as E, and the callee is reached through two levels of calls (three returns per iteration)
    .balign 16
leaf2:
    add x0, x0, x21
    eor x0, x0, x0, lsr #3
    ret
    .balign 16
mid2:
    stp x29, x30, [sp, #-16]!
    bl leaf2
    add x0, x0, #3
    ldp x29, x30, [sp], #16
    ret
    .balign 16
top2:
    stp x29, x30, [sp, #-16]!
    bl mid2
    add x0, x0, #5
    ldp x29, x30, [sp], #16
    ret
.macro WORK
    add x9, x9, x22
    eor x10, x10, x9, lsr #7
    add x11, x11, x10
    eor x12, x12, x11, lsl #3
    add x13, x13, x12
    eor x14, x14, x13, lsr #5
    add x15, x15, x14
    eor x9, x9, x15
    add x10, x10, x22
    eor x11, x11, x10, lsr #7
    add x12, x12, x11
    eor x13, x13, x12, lsl #3
    add x14, x14, x13
    eor x15, x15, x14, lsr #5
    add x9, x9, x15
    eor x10, x10, x9
    add x11, x11, x22
    eor x12, x12, x11, lsr #7
    add x13, x13, x12
    eor x14, x14, x13, lsl #3
    add x15, x15, x14
    eor x9, x9, x15, lsr #5
    add x10, x10, x9
    eor x11, x11, x10
    str x11, [sp, #-8]
    ldr x12, [sp, #-8]
    add x13, x13, x12
    eor x14, x14, x13
.endm
.macro RUN2 name, callee, dep
    .globl \name
    .type \name, %function
    .balign 16
\name:
    stp x29, x30, [sp, #-48]!
    stp x19, x20, [sp, #16]
    stp x21, x22, [sp, #32]
    mov x20, x0
    mov x21, #7
    mov x19, #0
    mov x22, #12345
1:
.if \dep
    add x0, x0, #1
    bl \callee
.else
    mov x0, x22
    bl \callee
    add x19, x19, x0
.endif
    WORK
    subs x20, x20, #1
    b.ne 1b
.if \dep
.else
    mov x0, x19
.endif
    ldp x19, x20, [sp, #16]
    ldp x21, x22, [sp, #32]
    ldp x29, x30, [sp], #48
    ret
.endm
    RUN2 run_E, leaf2, 0
    RUN2 run_F, leaf2, 1
    RUN2 run_G, top2, 0
