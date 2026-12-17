/* Untranslated supervisor. Launch a real, independent ELF under the
 * translator and wait for its exit before powering the guest off. */
#include "dynamic.h"
.text
.global _start
_start:
    mov x0, #17                     // SIGCHLD
    mov x1, #0
    mov x8, #220                    // clone
    svc #0
    tbnz x0, #63, fail
    cbz x0, child
    adr x1, status
    mov x2, #0
    mov x3, #0
    mov x8, #260                    // wait4
    svc #0
    tbnz x0, #63, fail
    adr x1, status
    ldr w1, [x1]
    cbnz w1, fail
    adr x1, passed
    b finish
child:
    mov x0, #-100
    adr x1, config
    mov x2, #0
    mov x3, #0
    mov x8, #56                     // openat
    svc #0
    tbnz x0, #63, child_fail
    mov x19, x0
    adr x1, settings
    mov x2, #8
    mov x8, #63
    svc #0
    cmp x0, #8
    b.ne child_fail
    mov x0, x19
    mov x8, #57
    svc #0
    adr x9, settings
    ldp w1, w4, [x9]
    cbz w1, launch                  // native control
    mov w0, #(SB_ARM_DYNAMIC & 65535)
    movk w0, #(SB_ARM_DYNAMIC >> 16), lsl #16
    adr x2, runtime
    mov x3, #(runtime_end-runtime)
    mov x8, #167
    svc #0
    cbnz x0, child_fail
launch:
    adr x0, path
    adr x1, argv
    mov x2, #0
    mov x8, #221
    svc #0
child_fail:
    mov x0, #120
    mov x8, #93
    svc #0
fail:
    adr x1, failed
finish:
    mov x0, #1
    mov x2, #13
    mov x8, #64
    svc #0
    mov w0, #0xdead
    movk w0, #0xfee1, lsl #16
    mov w1, #0x1969
    movk w1, #0x2812, lsl #16
    mov w2, #0xfedc
    movk w2, #0x4321, lsl #16
    mov x3, #0
    mov x8, #142
    svc #0
    .inst 0
passed: .ascii "DYNAMIC PASS\n"
failed: .ascii "DYNAMIC FAIL\n"
path: .asciz "/app"
config: .asciz "/settings"
.balign 8
runtime:
    .incbin "runtime"
runtime_end:
.data
argv: .quad path, 0
.bss
.balign 8
status: .skip 8
settings: .skip 8
.section .note.GNU-stack,"",%progbits
