/* ARM64 Linux PID 1. The decoder fills the reserved slots before exec.
 * The unmarked supervisor runs the real source instructions, arms the
 * boundary and execs itself. The second pass runs the translated bytes. */
#include "boundary.h"

.macro operation key
    mov w0, #(\key & 65535)
    movk w0, #(\key >> 16), lsl #16
.endm

.macro arm table, count, error, reserved=0
    operation SB_ARM_EXEC
    .ifc \table,NULL
    mov x1, #0
    .else
    adr x1, \table
    .endif
    mov x2, \count
    mov x3, #\reserved
    mov x4, #0
    mov x8, #167                // prctl
    svc #0
    cmn x0, #\error
    b.ne boot_error
.endm

.macro row start, end, pc, kind, reg=0
    .hword \start, \end, \pc
    .byte \kind, \reg
.endm

// Apply exactly the same checks to native and translated execution.
.macro verify_program error
    cmp x0, #1
    b.ne \error
    cmp x18, #31
    b.ne \error
    adr x9, program
    cmp x19, x9
    b.ne \error
    adr x9, _start
    cmp x20, x9
    b.ne \error
    cmp x22, #0x57
    b.ne \error
    adr x9, direct_return
    cmp x24, x9
    b.ne \error
    adr x9, indirect_return
    cmp x25, x9
    b.ne \error
    cmp x26, #0x57
    b.ne \error
    cmp x27, #31
    b.ne \error
.endm

.text
.balign 4096
.global _start
_start:
    b supervisor
    // Layout read by the test launcher. All offsets are relative to _start.
    .word program-_start, program_end-program, translated_done-_start
    .word targets-_start, syscall-_start, SB_BAD_PC, extra_rows-_start
supervisor:
    mov x8, #172                 // getpid
    svc #0
    cmp x0, #1
    b.ne boot_error
    // Reject malformed tables without partially arming the next exec.
    arm rows, row_count, 22, 1
    arm rows, 0, 22
    arm rows, (SB_MAX_ROWS+1), 22
    arm NULL, 1, 14
    arm bad_range, 1, 22
    arm bad_kind, 1, 22
    arm bad_gap, 2, 22
    arm bad_overlap, 2, 22
    arm bad_target, 2, 22
    arm bad_spill, 2, 22
    adr x12, sample
    adr x13, value
    adr x15, native_done
    b program
native_done:
    verify_program boot_error
    adr x9, extra_rows
    ldr w10, [x9], #8
    cbz w10, boot_error
    mov w19, #row_count
    add x19, x19, x10
    cmp x19, #SB_MAX_ROWS
    b.hi boot_error
    adr x11, rows_end
1:
    ldr x12, [x9], #8
    str x12, [x11], #8
    subs w10, w10, #1
    b.ne 1b
    arm rows, x19, 0
    arm rows, x19, 16          // already armed
    adr x9, rows
    str xzr, [x9]               // the kernel owns the validated copy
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

.org 1024
extra_rows:
    .space 8 + SB_MAX_ROWS * SB_ROW_BYTES
targets:
    .space 64 * 4
sample:
    .quad 0x57

// One real application store and its logical continuation. The translated
// sequence needs several instructions with different recovery rules.
.org 3072
store_pc:
    str x11, [x10], #8
next_pc:
    .inst 0

// This is the decoder input. Calls, jumps and reads name logical addresses.
.org 3328
program:
    mov x18, #0
    mov x4, #7
1:
    add x18, x18, x4
    subs x4, x4, #1
    b.ne 1b
    adr x19, program
    adrp x20, _start
    ldr x22, sample
    mov x5, #2
2:
    bl direct_call
direct_return:
    subs x5, x5, #1
    b.ne 2b                    // backward edge over a multi-word call
    adr x30, indirect_call
    blr x30
indirect_return:
    b.ne wrong_path            // indirect dispatch must preserve NZCV
    cbz x4, 3f
    b wrong_path
3:
    adr x3, jump_target
    br x3
wrong_path:
    mov x18, #0
    b program_end
direct_call:
    mov x24, x30
    add x18, x18, #1
    ret
indirect_call:
    mov x25, x30
    add x18, x18, #1
    ret
jump_target:
    cbnz x4, wrong_path
    tbnz x18, #4, 4f
    b wrong_path
4:
    mov x8, #172
    svc #0
program_load:
    ldr x26, [x12]
    str x18, [x13]
    ldr x27, [x13]
program_end:
    br x15                      // only used by the unmarked native pass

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

    mov x28, #10
    mov x25, #0
    mov x9, #0x111
    mov x10, #0
    mov x11, #0x5a
    cmp x11, #0x5a
    b expanded
rows_done:
    b.ne fail                   // NZCV survived all three interruptions
    cmp x25, #3
    b.ne fail
    cmp x9, #0x222
    b.ne fail
    adr x12, stored
    ldp x13, x14, [x12]
    cmp x13, #0x5a
    b.ne fail
    cbnz x14, fail
    add x12, x12, #8
    cmp x10, x12
    b.ne fail
    print rows_ok

    mov x28, #11
    mov x12, #0                 // force a fault after the relocated SVC
    adr x13, value
    mov x14, #0
    b translated
decoded:
    print decoded_ok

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
    cmp x28, #10
    b.eq on_rows
    cmp x28, #11
    b.eq on_program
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
on_program:
    cmp x0, #11
    b.ne fail
    adr x11, program_load
    cmp x9, x11
    b.ne fail
    ldr x11, [x1, #16]
    cbnz x11, fail
    cbnz x14, fail
    adr x11, sample
    str x11, [x2, #(REG + 12*8)]
    mov x11, #1
    str x11, [x2, #(REG + 14*8)]
    b return_handler
on_rows:
    cmp x10, #77                // application X16, never the spill
    b.ne fail
    ldr x12, [x2, #(REG + 9*8)]
    ldr x13, [x1, #16]          // si_addr
    adr x14, store_pc
    cmp x25, #2
    b.eq committed
    cmp x9, x14
    b.ne fail
    cmp x12, #0x111
    b.ne fail
    cbnz x25, retry_store
    cmp x0, #4                  // SIGILL inside the expansion
    b.ne fail
    cmp x13, x14
    b.ne fail
    b resume_store
retry_store:
    cmp x0, #11                 // SIGSEGV after borrowing X9
    b.ne fail
    cbnz x13, fail
    mov x12, #0x222
    str x12, [x2, #(REG + 9*8)]
    adr x12, stored
    str x12, [x2, #(REG + 10*8)]
    b resume_store
committed:
    cmp x0, #4                  // SIGILL before restoring X9
    b.ne fail
    adr x14, next_pc
    cmp x9, x14
    b.ne fail
    cmp x13, x14
    b.ne fail
    cmp x12, #0x222
    b.ne fail
resume_store:
    add x12, x25, #1
    str x12, [x2, #(REG + 25*8)]
    b return_handler            // leave Linux's saved PC untouched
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
    cmp w10, #58
    b.lo 1f
    add w10, w10, #7           // stage A and above
1:
    strb w10, [x9]
    print failure
    b poweroff

.org SB_CACHE + 3072
expanded:
    cbnz x25, save_x9
    .inst 0
save_x9:
    mov x16, x9
borrowed:
    mov x9, x11
    str x9, [x10], #8
cleanup:
    .inst 0
    mov x9, x16
continued:
    b rows_done

.org SB_CACHE + 3328
translated:
    .space 512
translated_done:
    verify_program fail
    cmp x14, #1
    b.ne fail
    b decoded

.org SB_DISPATCH - 4
abort_cache:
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
.balign 8
rows:
    row 0, expanded-cache, 0, SB_LINEAR
    row expanded-cache, borrowed-cache, store_pc-_start, SB_EXPAND
    row borrowed-cache, cleanup-cache, store_pc-_start, SB_RESTORE, 9
    row cleanup-cache, continued-cache, next_pc-_start, SB_RESTORE, 9
    row continued-cache, translated-cache, next_pc-_start, SB_LINEAR
.equ row_count, (. - rows) / SB_ROW_BYTES
rows_end:
    .space (SB_MAX_ROWS-row_count) * SB_ROW_BYTES
bad_range:
    row 0, (SB_CACHE-1), 0, SB_LINEAR
bad_kind:
    row 0, SB_CACHE, 0, 99
bad_gap:
    row 0, 4, 0, SB_LINEAR
    row 8, SB_CACHE, 8, SB_LINEAR
bad_overlap:
    row 0, 8, 0, SB_LINEAR
    row 8, SB_CACHE, 4, SB_LINEAR
bad_target:
    row 0, 4, 0, SB_EXPAND
    row 4, SB_CACHE, 4, SB_RESTORE, 9
bad_spill:
    row 0, 4, 0, SB_EXPAND
    row 4, SB_CACHE, 0, SB_RESTORE, 31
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
init: .asciz "/probe"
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
rows_ok: .ascii "BOUNDARY ROWS\n"
.equ rows_ok_len, . - rows_ok
decoded_ok: .ascii "BOUNDARY DECODED\n"
.equ decoded_ok_len, . - decoded_ok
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
stored: .skip 16
value: .skip 8
counter: .skip 8
buffer: .skip 64
.balign 16
.skip 16384
stack_top:


.section .note.GNU-stack,"",%progbits
