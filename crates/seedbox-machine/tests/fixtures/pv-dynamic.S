/* No compiler symbols, relocations or gate addresses in this application.
 * Check X16/X17, arithmetic flags, indirect calls, and a CLONE_VM child. */
#include "dynamic.h"
.macro write label
    mov x0, #1
    adr x1, \label
    mov x2, #\label\()_len
    mov x8, #64
    svc #0
.endm
.macro stats dest
    mov w0, #(SB_STATS & 65535)
    movk w0, #(SB_STATS >> 16), lsl #16
    adr x1, \dest
    mov x2, #SB_STATS_BYTES
    mov x8, #167
    svc #0
    cbnz x0, failed
.endm
.text
.global _start
_start:
    mov x28, #1
    write ready
    mov x16, #0
    mov x17, #4096
    mov x18, #7
    .rept 70
    nop
    .endr
loop:
    add x16, x16, x18
    subs x17, x17, #1
    b.ne loop
    stats first
    mov x28, #2
    b.ne failed
    mov x28, #3
    mov x9, #28672
    cmp x16, x9
    b.ne failed
    cbnz x17, failed
    cmp x18, #7
    b.ne failed
    adr x9, first
    mov x28, #4
    ldr x10, [x9]                  // retries can also hit a published block
    cmp x10, #4094
    b.lo failed
    ldr x10, [x9, #16]             // READY, two fragments, loop including stats
    cmp x10, #4
    b.ne failed
    mov x28, #5
    ldr x10, [x9, #32]             // READY, two blocks, 4095 taken edges
    mov x11, #4098
    cmp x10, x11
    b.ne failed
    mov x28, #6
    mov x21, #3
    mov x17, #17
repeat_direct:
    cmp x17, #17
    bl direct
after_direct:
    b.ne failed
    adr x10, after_direct
    cmp x24, x10
    b.ne failed
    sub x21, x21, #1
    cbnz x21, repeat_direct
    // Same return instruction, a different logical link, unchanged flags.
    bl direct
other_return:
    b.ne failed
    adr x10, other_return
    cmp x24, x10
    b.ne failed
    cmp x17, #17
    b.ne failed
    mov x28, #7
    adr x30, indirect
    blr x30
after_indirect:
    b.ne failed
    adr x10, after_indirect
    cmp x25, x10
    b.ne failed
    mov x3, #3
    mov x14, #14
    mov x15, #15
    mov x17, #17
    adr x16, cold
    // Touch the application data before taking the reservation. The
    // indirect lookup below then faults only on private translator pages.
    adr x19, reserved_word
    str xzr, [x19]
    ldxr x20, [x19]
    add x20, x20, #1
    br x16
    b failed
direct:
    mov x24, x30
    ret
indirect:
    mov x25, x30
    ret
jumped:
    mov x28, #8
    write hot
    stats before_child
    mov x0, #0x111                  // CLONE_VM | SIGCHLD
    adr x1, stack_top
    mov x2, #0
    mov x3, #0
    mov x4, #0
    mov x8, #220
    svc #0
    cbz x0, child
    tbnz x0, #63, failed
    adr x1, status
    mov x2, #0
    mov x3, #0
    mov x8, #260
    svc #0
    tbnz x0, #63, failed
    adr x9, status
    ldr w10, [x9]
    cbnz w10, failed
    adr x9, child_state
    adr x11, before_child
    mov x28, #9
    ldr x10, [x9]
    ldr x12, [x11]
    cmp x10, x12
    b.ls failed
    sub x10, x10, x12
    cmp x10, #127
    b.lo failed
    ldr x10, [x9, #16]             // shared mm cache: only child's new blocks compile
    ldr x12, [x11, #16]
    cmp x10, x12
    b.ls failed
    sub x10, x10, x12
    cmp x10, #2
    b.lo failed
    cmp x10, #4
    b.hi failed
    ldr x10, [x9, #32]
    ldr x12, [x11, #32]
    cmp x10, x12
    b.ls failed
    sub x10, x10, x12
    cmp x10, #130
    b.lo failed
    stats last
    adr x9, last
    ldr x10, [x9]
    cmp x10, #4094
    b.lo failed
    ldr x10, [x9, #24]
    cbz x10, failed
    write private_ok
    // Cross a cold translation, a syscall and a warm return with all
    // 64 halves distinct. Integer loads check every bit of each register.
    mov x28, #0
    sub sp, sp, #1024
    mov x11, #0x0101010101010101
    mov x12, x11
    mov x13, #0
1:
    str x12, [sp, x13]
    add x12, x12, x11
    add x13, x13, #8
    cmp x13, #512
    b.ne 1b
    mov x9, #(1 << 22)
    msr fpcr, x9
    mov x9, #(1 << 27)
    msr fpsr, x9
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    ldr q\n, [sp, #(\n * 16)]
    .endr
    add sp, sp, #512
    mov x19, #2
1:
    mov x8, #172                  // getpid
    svc #0
    subs x19, x19, #1
    b.ne 1b
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    str q\n, [sp, #(\n * 16)]
    .endr
    mrs x9, fpcr
    eor x9, x9, #(1 << 22)
    cbnz x9, failed
    mrs x9, fpsr
    eor x9, x9, #(1 << 27)
    cbnz x9, failed
    mov x11, #0x0101010101010101
    mov x12, x11
    mov x13, #0
1:
    ldr x9, [sp, x13]
    cmp x9, x12
    b.ne failed
    add x12, x12, x11
    add x13, x13, #8
    cmp x13, #512
    b.ne 1b
    add sp, sp, #512
    write vectors
    mov x0, #0
    b exit
child:
    mov x17, #129
1:
    subs x17, x17, #1
    b.ne 1b
    stats child_state
    mov x0, #0
    b exit
    // Select a different, still unpopulated index page. The first lookup
    // faults with the target in X17 and the saved X14/X15 pair displaced.
    .balign 16384
cold:
    // With one runnable task there is no application-visible event between
    // LDXR and STXR. A retry would hide a reservation lost on a cold lookup.
    stxr w21, x20, [x19]
    cbnz w21, failed
    ldr x20, [x19]
    cmp x20, #1
    b.ne failed
    cmp x3, #3
    b.ne failed
    cmp x14, #14
    b.ne failed
    cmp x15, #15
    b.ne failed
    cmp x17, #17
    b.ne failed
    adr x9, cold
    cmp x16, x9
    b.eq jumped
failed:
    adr x1, digit
    add w28, w28, #48
    strb w28, [x1]
    write diagnostic
    mov x0, #31
exit:
    mov x8, #93
    svc #0
    .inst 0
ready: .ascii "DYNAMIC READY\n"
.equ ready_len, .-ready
hot: .ascii "DYNAMIC HOT\n"
.equ hot_len, .-hot
private_ok: .ascii "DYNAMIC PRIVATE\n"
.equ private_ok_len, .-private_ok
vectors: .ascii "DYNAMIC SIMD\n"
.equ vectors_len, .-vectors
.data
diagnostic: .ascii "DYNAMIC CHECK "
digit: .ascii "?\n"
.equ diagnostic_len, .-diagnostic
.bss
.balign 16
first: .skip SB_STATS_BYTES
before_child: .skip SB_STATS_BYTES
last: .skip SB_STATS_BYTES
child_state: .skip SB_STATS_BYTES
status: .skip 16
reserved_word: .skip 16
.skip 16384
stack_top:
.section .note.GNU-stack,"",%progbits
