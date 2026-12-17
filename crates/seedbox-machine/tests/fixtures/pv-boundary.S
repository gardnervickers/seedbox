/* ARM64 Linux PID 1. The first invocation is an ordinary supervisor.
 * Exec the same static ELF armed. The first page is then logical text,
 * the second page its hand-authored translation, the third the gates.
 * Zero-filled logical destinations trap if Linux ever skips dispatch. */
#include "boundary.h"

.macro operation key
    mov w0, #(\key & 65535)
    movk w0, #(\key >> 16), lsl #16
.endm

.text
.balign 4096
.global _start
_start:
    mov x8, #172                 // getpid
    svc #0
    cmp x0, #1
    b.ne boot_error
    operation SB_ARM_EXEC
    mov x1, #1                  // rejected reserved argument
    mov x2, #0
    mov x3, #0
    mov x4, #0
    mov x8, #167                // prctl
    svc #0
    cmn x0, #22
    b.ne boot_error
    operation SB_ARM_EXEC
    mov x1, #0
    svc #0
    cbnz x0, boot_error
    adr x0, init
    adr x1, argv
    mov x2, #0
    mov x8, #221                // execve
    svc #0
boot_error:
    mov x0, #1
    adr x1, boot_failed
    mov x2, #boot_failed_len
    mov x8, #64
    svc #0
    mov x8, #93
    svc #0

/* X16 belongs to the dispatcher. X17 is the logical successor.
 * Linux can rewind by one instruction to the gate branch itself. */
.macro enter site
    adr x17, 99f
    sub x17, x17, #SB_CACHE
    b \site
99:
.endm
.macro call number
    mov x8, #\number
    enter syscall
.endm
.macro print label
    mov x0, #1
    adr x1, \label
    mov x2, #\label\()_len
    call 64
.endm
.macro query key
    operation \key
    call 167
.endm
.macro check_period period, expected
    mov w21, #\period
    mov w22, w21
    mov w23, #10000
    query SB_CHARGES
    mov x24, x0
1:
    sub w22, w22, #1
    cbnz w22, 2f
    mov w22, w21
    enter progress
2:
    subs w23, w23, #1
    b.ne 1b
    query SB_CHARGES
    sub x0, x0, x24
    mov x9, #\expected
    cmp x0, x9
    b.ne fail
.endm

// Linux validates the signature in the original address space.
.org SB_CACHE - 8
    .inst 0xd428bc00
abort_ip:
    .inst 0

.org SB_CACHE
cache:
    mov x28, #1
    ldr x9, [sp]
    cmp x9, #1                  // argc
    b.ne fail
    mrs x9, tpidr_el0
    cbnz x9, fail
    add x9, sp, #32             // argc, argv[0], NULL, empty envp
auxv:
    ldp x10, x11, [x9], #16
    cbz x10, fail
    cmp x10, #9                 // AT_ENTRY remains the logical entry
    b.ne auxv
    adr x10, _start
    cmp x11, x10
    b.ne fail
    query SB_REDIRECTS
    cbz x0, fail
    adr x0, cache
    enter fetch
    adr x9, cache
    ldr w10, [x9]
    cmp x0, x10
    b.ne fail
    mov x0, sp                  // non-executable
    enter fetch
    cmn x0, #14
    b.ne fail
    print ready
    mov x28, #2
    check_period 1, 10000
    check_period 2, 5000
    check_period 32, 312
    check_period 97, 103
    check_period 10000, 1
    check_period -1, 0
    print charged

    // Check that even clock_gettime returns through the dispatcher.
    mov x28, #3
    query SB_REDIRECTS
    mov x21, x0
    mov x0, #1
    adr x1, timestamp
    call 113
    cbnz x0, fail
    query SB_REDIRECTS
    sub x0, x0, x21
    cmp x0, #2
    b.lo fail

    // Linux sees only logical handler and restorer addresses.
    adr x0, action
    adr x1, handler
    sub x1, x1, #SB_CACHE
    str x1, [x0]
    adr x1, restorer
    sub x1, x1, #SB_CACHE
    str x1, [x0, #16]
    mov x0, #4                  // SIGILL
    bl install
    mov x0, #11                 // SIGSEGV
    bl install

    // Preserve flags, a vector, an application register and the committed
    // increment across SIGILL and a data fault. Neither handler returns to
    // the faulting PC. The first one edits the displaced X16 as well.
    mov x28, #4
    mov x20, #37
    mov x21, sp
    movi v0.16b, #0x55
    cmp x20, #37
    enter progress
    b.ne fail
ill:
    .inst 0
    b fail
after_ill:
    cmp x20, #42
    b.ne fail
    umov w9, v0.b[0]
    cmp w9, #0x55
    b.ne fail
    mov x28, #5
    adr x10, counter
    ldr x11, [x10]
    add x11, x11, #1
    str x11, [x10]
    mov x9, #0
fault:
    ldr x9, [x9]
    b fail
after_fault:
    ldr x11, [x10]
    cmp x11, #1
    b.ne fail
    print recovered

    // With a real rseq registration, a pre-commit signal must put the
    // logical abort PC in the signal frame. Retry through the progress
    // gate and commit once. A second signal at post_commit must stay there.
    mov x28, #9
    mov x2, #0
    bl register_rseq
    adr x19, area
    adr x20, critical
    mov x24, #0
    mov x27, #0
    adr x25, before_commit
    adr x26, abort_ip
try_commit:
    str x20, [x19, #8]
begin_cs:
    cbnz x27, commit
before_commit:
    .inst 0
    b fail
aborted:
    cbnz x27, fail
    cmp x24, #1                // the pre-commit handler actually ran
    b.ne fail
    mov x27, #1
    adr x25, post_commit
    sub x26, x25, #SB_CACHE
    b try_commit
commit:
    enter progress
    adr x9, commits
    ldr x10, [x9]
    add x10, x10, #1
    str x10, [x9]
post_commit:
    .inst 0
after_commit:
    cmp x24, #2
    b.ne fail
    adr x9, commits
    ldr x10, [x9]
    cmp x10, #1
    b.ne fail
    mov x2, #1                 // RSEQ_FLAG_UNREGISTER
    bl register_rseq
    print rseq_ok

    // A second task interrupts a real blocking read. Observe the sleeping
    // reader via procfs, then wait for the handler's ack before writing.
    mov x28, #6
    adr x0, proc
    adr x1, mountpoint
    adr x2, proc
    mov x3, #0
    mov x4, #0
    call 40                     // mount
    cbnz x0, fail
    adr x0, payload
    mov x1, #0
    call 59                     // pipe2
    cbnz x0, fail
    adr x0, ack
    mov x1, #0
    call 59
    cbnz x0, fail
    adr x9, action
    mov w10, #4
    movk w10, #0x0400, lsl #16        // SA_SIGINFO | SA_RESTORER
    str x10, [x9, #8]
    mov x0, #10                 // SIGUSR1
    bl install
    mov x23, #0                 // first read should return EINTR
    mov x0, #0x900              // CLONE_VM | CLONE_SIGHAND | CLONE_THREAD
    movk x0, #9, lsl #16        // also CLONE_SETTLS
    adr x1, stack_top
    mov x2, #0
    adr x3, child_tls
    mov x4, #0
    call 220                    // clone
    tbnz x0, #63, fail
    cbz x0, sender
    mrs x9, tpidr_el0
    cbnz x9, fail
    mov x28, #7
read_payload:
    adr x9, payload
    ldr w0, [x9]
    adr x1, result
    mov x2, #1
    call 63
after_read:
    cbnz x23, check_payload
    cmn x0, #4                 // -EINTR
    b.ne fail
    adr x9, handled
    ldr w10, [x9]
    cmp w10, #1
    b.ne fail
    print interrupted
    adr x9, action
    ldr x10, [x9, #8]
    orr x10, x10, #0x10000000  // now enable SA_RESTART
    str x10, [x9, #8]
    mov x0, #10
    bl install
    mov x23, #1
    bl acknowledge              // sender may start observing the second read
    b read_payload
check_payload:
    cmp x0, #1
    b.ne fail
    adr x9, result
    ldrb w10, [x9]
    cmp w10, #0x61
    b.ne fail
    adr x9, handled
    ldr w10, [x9]
    cmp w10, #2
    b.ne fail
    print restarted
    print passed
poweroff:
    mov w0, #0xdead
    movk w0, #0xfee1, lsl #16
    mov w1, #0x1969
    movk w1, #0x2812, lsl #16
    mov w2, #0xfedc
    movk w2, #0x4321, lsl #16
    mov x3, #0
    call 142                    // reboot(POWER_OFF)
    b fail

register_rseq:
    adr x0, area
    mov x1, #32
    mov w3, #0xbc00
    movk w3, #0xd428, lsl #16
    call 293                    // rseq
    cbnz x0, fail
    ret

install:
    adr x1, action
    mov x2, #0
    mov x3, #8
    call 134                    // rt_sigaction
    cbnz x0, fail
    ret

/* AArch64 UAPI: uc_mcontext is 16-byte aligned at 176. Its first word
 * is fault_address, followed by x0..x30, sp, pc and pstate. */
.equ REG, 184
.equ PC, REG + 32*8
handler:
    ldr x9, [x2, #PC]
    ldr x10, [x2, #(REG + 16*8)]
    ldr x11, [x2, #(REG + 31*8)]
    cmp x11, x21
    b.ne fail
    cmp x0, #10
    b.eq on_usr1
    cmp x0, #11
    b.eq on_segv
    cmp x28, #9
    b.eq on_rseq
    cbnz x10, fail
    adr x11, ill
    sub x11, x11, #SB_CACHE
    cmp x9, x11
    b.ne fail
    ldr x12, [x1, #16]         // siginfo.si_addr for SIGILL
    cmp x12, x11
    b.ne fail
    mov x10, #77
    str x10, [x2, #(REG + 16*8)]
    mov x10, #42
    str x10, [x2, #(REG + 20*8)]
    movi v0.16b, #0
    adr x9, after_ill
    b edit
on_rseq:
    cmp x9, x26
    b.ne fail
    ldr x11, [x1, #16]
    sub x12, x25, #SB_CACHE
    cmp x11, x12
    b.ne fail
    ldr x11, [x19, #8]         // Linux cleared rseq_cs
    cbnz x11, fail
    add x11, x24, #1
    str x11, [x2, #(REG + 24*8)]
    cbz x27, return_handler
    adr x9, after_commit
    b edit
on_segv:
    cmp x10, #77
    b.ne fail
    adr x11, fault
    sub x11, x11, #SB_CACHE
    cmp x9, x11
    b.ne fail
    ldr x12, [x1, #16]         // data fault keeps the null address
    cbnz x12, fail
    adr x9, after_fault
edit:
    sub x9, x9, #SB_CACHE
    str x9, [x2, #PC]
    b return_handler
on_usr1:
    adr x11, after_read
    sub x11, x11, #SB_CACHE
    cbnz x23, check_rewind
    ldr x12, [x2, #REG]
    cmn x12, #4                // handler sees EINTR and the successor PC
    b.ne fail
    b check_resume
check_rewind:
    sub x11, x11, #4           // Linux rewound the application SVC
    ldr x12, [x2, #REG]
    adr x13, payload
    ldr w13, [x13]
    cmp x12, x13               // original read fd restored
    b.ne fail
check_resume:
    cmp x9, x11
    b.ne fail
    adr x9, handled
    ldr w10, [x9]
    add w10, w10, #1
    str w10, [x9]
    cbz x23, return_handler
    mov x19, x30
    bl acknowledge
    mov x30, x19
    b return_handler
acknowledge:
    adr x9, ack
    ldr w0, [x9, #4]
    adr x1, token
    mov x2, #1
    call 64
    cmp x0, #1
    b.ne fail
    ret
return_handler:
    add x30, x30, #SB_CACHE
    ret
restorer:
    call 139                    // rt_sigreturn
    b fail

sender:
    mov x28, #8
    adr x9, stack_top
    cmp sp, x9
    b.ne fail
    adr x9, child_tls
    mrs x10, tpidr_el0
    cmp x10, x9
    b.ne fail
    query SB_CHARGES
    cbnz x0, fail
observe:
    mov x0, #-100
    adr x1, state_path
    mov x2, #0
    mov x3, #0
    call 56                     // openat
    tbnz x0, #63, fail
    mov x19, x0
    adr x1, buffer
    mov x2, #64
    call 63
    cmp x0, #3
    b.lt fail
    mov x0, x19
    call 57                     // close
    adr x9, buffer
    ldrh w10, [x9]
    mov w11, #0x3336            // "63"
    cmp w10, w11
    b.ne retry
    ldrb w10, [x9, #2]
    cmp w10, #32
    b.eq signal_reader
retry:
    call 124                    // sched_yield
    b observe
signal_reader:
    mov x0, #1
    mov x1, #1
    mov x2, #10
    call 131                    // tgkill
    cbnz x0, fail
    adr x9, ack
    ldr w0, [x9]
    adr x1, buffer
    mov x2, #1
    call 63
    cmp x0, #1
    b.ne fail
    cbnz x23, send_payload
    mov x23, #1
    b observe
send_payload:
    adr x9, payload
    ldr w0, [x9, #4]
    adr x1, token
    mov x2, #1
    call 64
    cmp x0, #1
    b.ne fail
    mov x0, #0
    call 93
fail:
    adr x9, stage
    add w10, w28, #48
    strb w10, [x9]
    print failure
    b poweroff

.org SB_DISPATCH - 4
    b aborted                  // translation of abort_ip
.org SB_DISPATCH
    add x16, x16, #SB_CACHE
    br x16
.org SB_SYSCALL
syscall:
    svc #0
.org SB_PROGRESS
progress:
    brk #SB_PAY_BRK
.org SB_FETCH
fetch:
    brk #SB_READ_BRK
.org SB_BAD_PC
    svc #0

.data
.balign 32
critical: .quad 0, begin_cs - SB_CACHE, post_commit - begin_cs, abort_ip
area: .zero 32
commits: .quad 0
argv: .quad init, 0
action: .quad 0, 0x14000004, 0, 0  // SA_RESTART | SA_RESTORER | SA_SIGINFO
payload: .quad 0
ack: .quad 0
handled: .quad 0
timestamp: .quad 0, 0
token: .ascii "a"
result: .byte 0
init: .asciz "/init"
proc: .asciz "proc"
mountpoint: .asciz "/sys"
state_path: .asciz "/sys/1/syscall"
boot_failed: .ascii "BOUNDARY BOOT ERROR\n"
.equ boot_failed_len, . - boot_failed
ready: .ascii "BOUNDARY READY\n"
.equ ready_len, . - ready
charged: .ascii "BOUNDARY CHARGED\n"
.equ charged_len, . - charged
recovered: .ascii "BOUNDARY RECOVERED\n"
.equ recovered_len, . - recovered
rseq_ok: .ascii "BOUNDARY RSEQ\n"
.equ rseq_ok_len, . - rseq_ok
interrupted: .ascii "BOUNDARY EINTR\n"
.equ interrupted_len, . - interrupted
restarted: .ascii "BOUNDARY RESTARTED\n"
.equ restarted_len, . - restarted
passed: .ascii "BOUNDARY PASS\n"
.equ passed_len, . - passed
failure: .ascii "BOUNDARY FAIL "
stage: .ascii "?\n"
.equ failure_len, . - failure
.bss
.balign 4096
child_tls: .skip 16
counter: .skip 8
buffer: .skip 64
.balign 16
.skip 16384
stack_top:


.section .note.GNU-stack,"",%progbits
