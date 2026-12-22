/* Signal frames, handler-side rewrites, deep nesting and jumps.
 *
 * The translator runs the application's instructions from a private cache, so
 * Linux must never put a translated address or a borrowed register in a
 * signal frame: the kernel recovers the thread to its logical PC and its own
 * registers before Linux builds the frame, and translated code resumes from
 * whatever the frame holds at rt_sigreturn. This fixture checks that contract
 * from the application's side.
 *
 * Frames. A site loads a full pattern -- every general register including the
 * ones the translator reserves, the condition flags, all vector registers and
 * the floating-point control and status words -- records its stack pointer
 * and then faults, traps, or loops until a sibling thread or a timer
 * interrupts it. The handler compares the whole frame with the pattern, with
 * and without an alternate stack, then repairs the access or steps over the
 * trap.
 *
 * Rewrites. The handler replaces the PC, the stack pointer and every one of
 * those registers; a landing pad records what the application resumed with.
 *
 * Nesting. A signal nests to a fixed depth on the thread stack, and from the
 * deepest level a second one nests on the alternate stack. Every level loads
 * canary registers, raises the next from its own system call and compares
 * the canaries once the levels above it have returned.
 *
 * Jumps. siglongjmp leaves a fault handler without rt_sigreturn.
 *
 * Left out: blocked masks, SA_RESETHAND and SS_AUTODISARM, which Linux keeps
 * without the translator's help; DWARF unwinding through a frame; and AVX and
 * wider state in the AMD64 XSAVE area, of which only the SSE registers and
 * MXCSR are checked.
 *
 * The guest's clock advances only inside the kernel, so an asynchronous
 * delivery lands at a system call's successor or, in translated code, at the
 * block head where a payment trap recovered the thread. A sibling runs only
 * when the loop yields and reaches just the first. The timer covers the
 * second: it expires over the loop's stretch of short blocks, and a
 * translated run must see at least one delivery there.
 *
 * Nothing depends on host timing. The loop publishes its readiness from its
 * own first instruction and the sender waits for that, then keeps one signal
 * in flight and waits for the handler's acknowledgement before the next. The
 * loop yields, so one guest CPU runs both. The timer's delays are guest time.
 * Every delivery is therefore the loop's, and a PC outside it is a translated
 * address rather than an early signal. */
#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stddef.h>
#include <sys/mman.h>
#include <time.h>
#include <ucontext.h>
#define SB_FIXTURE "SIGNALS"
#include "guest_translator_support.h"

#define STR_(x) #x
#define STR(x) STR_(x)

/* The fixture's own stream, so every period draws the same patterns. */
static uint64_t stream = 0x9e3779b97f4a7c15ull;
static uint64_t next_value(void)
{
    stream ^= stream << 13;
    stream ^= stream >> 7;
    stream ^= stream << 17;
    return stream;
}

/* ---- The register pattern a site loads and a handler reads back.
 *
 * The assembly below addresses this by byte offset, so the layout is fixed
 * here and asserted once. A captured frame uses the same layout, with the PC
 * the site itself never reads. */
#define PAT_SP 248
#define PAT_FLAGS 256
#define PAT_FPCR 264
#define PAT_FPSR 272
#define PAT_V 288

struct pattern {
    uint64_t x[31];
    uint64_t sp;
    uint64_t flags;
    uint64_t fpcr, fpsr;
    uint64_t pc;
    __uint128_t v[32];
};

_Static_assert(offsetof(struct pattern, sp) == PAT_SP, "pattern sp");
_Static_assert(offsetof(struct pattern, flags) == PAT_FLAGS, "pattern flags");
_Static_assert(offsetof(struct pattern, fpcr) == PAT_FPCR, "pattern fpcr");
_Static_assert(offsetof(struct pattern, fpsr) == PAT_FPSR, "pattern fpsr");
_Static_assert(offsetof(struct pattern, v) == PAT_V, "pattern vectors");

/* The loop publishes its readiness through pv_spin_live from inside the range
 * every delivery is judged against, and leaves once pv_spin_flag is set. */
volatile int pv_spin_flag, pv_spin_live;
#define SPIN_BLOCKS 2000
/* What a repaired access finally moved. */
volatile uint64_t pv_result;

#if defined(__aarch64__)

#define FRAME_PC(uc) ((uc)->uc_mcontext.pc)
/* The register a faulting access addresses memory through. */
#define FRAME_ADDRESS(uc) ((uc)->uc_mcontext.regs[0])
#define TRAP_LENGTH(sig) 4
#define BREAK_CODE TRAP_BRKPT
#define BREAK_PC ((uint64_t)(uintptr_t)pv_break_at)
#define BREAK_ADDRESS BREAK_PC
#define UNDEFINED_CODE ILL_ILLOPC
#define PAT_REGS 31
#define PAT_VECS 32
/* NZCV in a saved PSTATE. */
#define FLAG_MASK 0xf0000000
/* Rounding mode, flush to zero and default NaN. */
#define CONTROL_MASK ((3u << 22) | (3u << 24))
#define CONTROL_A (3u << 22)
#define CONTROL_B ((1u << 22) | (1u << 25))
/* The cumulative exception bits and the saturation flag. */
#define STATUS_MASK 0x0800009fu
#define STATUS_A 0x11u
#define STATUS_B 0x08000002u
/* sched_yield returns in X0 and the loop keeps its number in X8. */
#define LOOP_SKIP ((1ull << 0) | (1ull << 8))

/* Load the pattern, record the stack pointer, run one shape and come back.
 * Every site shares the prologue, so the frame a handler sees differs only
 * in the instruction that raised the signal. The pattern's X0 carries the
 * address a faulting shape uses. */
__asm__(".text\n"
        ".p2align 2\n"
        ".macro sb_enter\n"
        " sub sp, sp, #176\n"
        " stp x29, x30, [sp, #0]\n"
        " stp x19, x20, [sp, #16]\n"
        " stp x21, x22, [sp, #32]\n"
        " stp x23, x24, [sp, #48]\n"
        " stp x25, x26, [sp, #64]\n"
        " stp x27, x28, [sp, #80]\n"
        " stp d8, d9, [sp, #96]\n"
        " stp d10, d11, [sp, #112]\n"
        " stp d12, d13, [sp, #128]\n"
        " stp d14, d15, [sp, #144]\n"
        " mrs x9, fpcr\n str x9, [sp, #160]\n"
        " mrs x9, fpsr\n str x9, [sp, #168]\n"
        " mov x9, sp\n"
        " str x9, [x0, #" STR(PAT_SP) "]\n"
        " add x9, x0, #" STR(PAT_V) "\n"
        " ld1 {v0.2d, v1.2d, v2.2d, v3.2d}, [x9], #64\n"
        " ld1 {v4.2d, v5.2d, v6.2d, v7.2d}, [x9], #64\n"
        " ld1 {v8.2d, v9.2d, v10.2d, v11.2d}, [x9], #64\n"
        " ld1 {v12.2d, v13.2d, v14.2d, v15.2d}, [x9], #64\n"
        " ld1 {v16.2d, v17.2d, v18.2d, v19.2d}, [x9], #64\n"
        " ld1 {v20.2d, v21.2d, v22.2d, v23.2d}, [x9], #64\n"
        " ld1 {v24.2d, v25.2d, v26.2d, v27.2d}, [x9], #64\n"
        " ld1 {v28.2d, v29.2d, v30.2d, v31.2d}, [x9], #64\n"
        " ldr x9, [x0, #" STR(PAT_FPCR) "]\n msr fpcr, x9\n"
        " ldr x9, [x0, #" STR(PAT_FPSR) "]\n msr fpsr, x9\n"
        " ldr x9, [x0, #" STR(PAT_FLAGS) "]\n msr nzcv, x9\n"
        " mov x30, x0\n"
        " ldp x0, x1, [x30, #0]\n"
        " ldp x2, x3, [x30, #16]\n"
        " ldp x4, x5, [x30, #32]\n"
        " ldp x6, x7, [x30, #48]\n"
        " ldp x8, x9, [x30, #64]\n"
        " ldp x10, x11, [x30, #80]\n"
        " ldp x12, x13, [x30, #96]\n"
        " ldp x14, x15, [x30, #112]\n"
        " ldp x16, x17, [x30, #128]\n"
        " ldp x18, x19, [x30, #144]\n"
        " ldp x20, x21, [x30, #160]\n"
        " ldp x22, x23, [x30, #176]\n"
        " ldp x24, x25, [x30, #192]\n"
        " ldp x26, x27, [x30, #208]\n"
        " ldp x28, x29, [x30, #224]\n"
        " ldr x30, [x30, #240]\n"
        ".endm\n"
        ".macro sb_leave\n"
        " ldr x9, [sp, #160]\n msr fpcr, x9\n"
        " ldr x9, [sp, #168]\n msr fpsr, x9\n"
        " ldp x19, x20, [sp, #16]\n"
        " ldp x21, x22, [sp, #32]\n"
        " ldp x23, x24, [sp, #48]\n"
        " ldp x25, x26, [sp, #64]\n"
        " ldp x27, x28, [sp, #80]\n"
        " ldp d8, d9, [sp, #96]\n"
        " ldp d10, d11, [sp, #112]\n"
        " ldp d12, d13, [sp, #128]\n"
        " ldp d14, d15, [sp, #144]\n"
        " ldp x29, x30, [sp, #0]\n"
        " add sp, sp, #176\n"
        " ret\n"
        ".endm\n"
        ".globl pv_store_site, pv_store_at\n"
        "pv_store_site:\n sb_enter\n"
        "pv_store_at: str x1, [x0]\n"
        " sb_leave\n"
        ".globl pv_load_site, pv_load_at\n"
        "pv_load_site:\n sb_enter\n"
        "pv_load_at: ldr x9, [x0]\n"
        /* After the fault; X10 is nobody's witness from here on. */
        " adrp x10, pv_result\n add x10, x10, #:lo12:pv_result\n str x9, [x10]\n"
        " sb_leave\n"
        ".globl pv_break_site, pv_break_at\n"
        "pv_break_site:\n sb_enter\n"
        "pv_break_at: brk #0x7\n"
        " sb_leave\n"
        ".globl pv_undefined_site, pv_undefined_at\n"
        "pv_undefined_site:\n sb_enter\n"
        "pv_undefined_at: .inst 0x00000000\n"
        " sb_leave\n"
        /* Each turn yields once and then computes in short blocks, for a timer
         * to expire over. Only the loop's own registers change, and the
         * pattern's flags stay live. */
        ".globl pv_spin_site, pv_spin_loop, pv_spin_yielded, pv_spin_end\n"
        "pv_spin_site:\n sb_enter\n"
        "pv_spin_loop:\n"
        " adrp x0, pv_spin_live\n add x0, x0, #:lo12:pv_spin_live\n"
        " mov x8, #1\n stlr w8, [x0]\n"
        "1: mov x8, #124\n"
        " svc #0\n"
        "pv_spin_yielded:\n"
        " mov x8, #" STR(SPIN_BLOCKS) "\n"
        "2: sub x8, x8, #1\n cbnz x8, 2b\n"
        " adrp x0, pv_spin_flag\n add x0, x0, #:lo12:pv_spin_flag\n"
        " ldr w0, [x0]\n"
        " cbz w0, 1b\n"
        "pv_spin_end:\n"
        " sb_leave\n");

/* Linux always writes the FPSIMD record first. */
static struct fpsimd_context *vector_record(ucontext_t *uc)
{
    struct fpsimd_context *record = (void *)uc->uc_mcontext.__reserved;
    require(record->head.magic == FPSIMD_MAGIC && record->head.size == sizeof(*record));
    return record;
}

static void capture(ucontext_t *uc, struct pattern *seen)
{
    const mcontext_t *m = &uc->uc_mcontext;
    const struct fpsimd_context *vectors = vector_record(uc);
    memcpy(seen->x, (const void *)m->regs, sizeof(seen->x));
    seen->pc = m->pc;
    seen->sp = m->sp;
    seen->flags = m->pstate;
    seen->fpcr = vectors->fpcr;
    seen->fpsr = vectors->fpsr;
    memcpy(seen->v, vectors->vregs, sizeof(seen->v));
}

static void rewrite(ucontext_t *uc, const struct pattern *to)
{
    mcontext_t *m = &uc->uc_mcontext;
    struct fpsimd_context *vectors = vector_record(uc);
    memcpy((void *)m->regs, to->x, sizeof(to->x));
    m->pc = to->pc;
    m->sp = to->sp;
    m->pstate = (m->pstate & ~(uint64_t)FLAG_MASK) | to->flags;
    vectors->fpcr = (uint32_t)to->fpcr;
    vectors->fpsr = (uint32_t)to->fpsr;
    memcpy(vectors->vregs, to->v, sizeof(to->v));
}

/* The landing pad records everything the application resumed with. It is
 * entered with a stack of its own and no return address, so it hands the
 * record to C, which leaves through siglongjmp. */
__asm__(".text\n"
        ".p2align 2\n"
        ".globl pv_landing\n"
        "pv_landing:\n"
        " sub sp, sp, #816\n"
        " stp x0, x1, [sp, #0]\n"
        " stp x2, x3, [sp, #16]\n"
        " stp x4, x5, [sp, #32]\n"
        " stp x6, x7, [sp, #48]\n"
        " stp x8, x9, [sp, #64]\n"
        " stp x10, x11, [sp, #80]\n"
        " stp x12, x13, [sp, #96]\n"
        " stp x14, x15, [sp, #112]\n"
        " stp x16, x17, [sp, #128]\n"
        " stp x18, x19, [sp, #144]\n"
        " stp x20, x21, [sp, #160]\n"
        " stp x22, x23, [sp, #176]\n"
        " stp x24, x25, [sp, #192]\n"
        " stp x26, x27, [sp, #208]\n"
        " stp x28, x29, [sp, #224]\n"
        " str x30, [sp, #240]\n"
        " add x9, sp, #816\n"
        " str x9, [sp, #" STR(PAT_SP) "]\n"
        " mrs x9, nzcv\n str x9, [sp, #" STR(PAT_FLAGS) "]\n"
        " mrs x9, fpcr\n str x9, [sp, #" STR(PAT_FPCR) "]\n"
        " mrs x9, fpsr\n str x9, [sp, #" STR(PAT_FPSR) "]\n"
        " add x9, sp, #" STR(PAT_V) "\n"
        " st1 {v0.2d, v1.2d, v2.2d, v3.2d}, [x9], #64\n"
        " st1 {v4.2d, v5.2d, v6.2d, v7.2d}, [x9], #64\n"
        " st1 {v8.2d, v9.2d, v10.2d, v11.2d}, [x9], #64\n"
        " st1 {v12.2d, v13.2d, v14.2d, v15.2d}, [x9], #64\n"
        " st1 {v16.2d, v17.2d, v18.2d, v19.2d}, [x9], #64\n"
        " st1 {v20.2d, v21.2d, v22.2d, v23.2d}, [x9], #64\n"
        " st1 {v24.2d, v25.2d, v26.2d, v27.2d}, [x9], #64\n"
        " st1 {v28.2d, v29.2d, v30.2d, v31.2d}, [x9], #64\n"
        " mov x0, sp\n"
        " bl pv_landed\n"
        " brk #0\n");

/* The registers Linux must preserve across a self-directed signal: the
 * pattern's X9-X15, X19-X28, V16-V23 and NZCV are loaded, the signal is
 * sent, and once the frame is unwound each one is compared again. X0 takes
 * the system call's result. */
__asm__(".text\n"
        ".p2align 2\n"
        ".globl pv_canary_kill, pv_canary_at\n"
        "pv_canary_kill:\n"
        " stp x29, x30, [sp, #-176]!\n"
        " stp x19, x20, [sp, #16]\n"
        " stp x21, x22, [sp, #32]\n"
        " stp x23, x24, [sp, #48]\n"
        " stp x25, x26, [sp, #64]\n"
        " stp x27, x28, [sp, #80]\n"
        " stp d8, d9, [sp, #96]\n"
        " stp d10, d11, [sp, #112]\n"
        " stp d12, d13, [sp, #128]\n"
        " stp d14, d15, [sp, #144]\n"
        " mov x16, x0\n"
        " mov x5, x1\n mov x6, x2\n mov x7, x3\n"
        " add x4, x16, #(" STR(PAT_V) " + 256)\n"
        " ld1 {v16.2d, v17.2d, v18.2d, v19.2d}, [x4], #64\n"
        " ld1 {v20.2d, v21.2d, v22.2d, v23.2d}, [x4], #64\n"
        " str x16, [sp, #160]\n"
        ".irp r, 9, 10, 11, 12, 13, 14, 15, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28\n"
        " ldr x\\r, [x16, #\\r * 8]\n"
        ".endr\n"
        " ldr x4, [x16, #" STR(PAT_FLAGS) "]\n"
        " mov x0, x5\n mov x1, x6\n mov x2, x7\n mov x8, #131\n"
        " msr nzcv, x4\n"
        " svc #0\n"
        "pv_canary_at:\n"
        " mrs x4, nzcv\n"
        " ldr x16, [sp, #160]\n"
        " mov x0, #0\n"
        ".irp r, 9, 10, 11, 12, 13, 14, 15, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28\n"
        " ldr x1, [x16, #\\r * 8]\n cmp x1, x\\r\n cinc x0, x0, ne\n"
        ".endr\n"
        ".irp v, 16, 17, 18, 19, 20, 21, 22, 23\n"
        " ldr x1, [x16, #(" STR(PAT_V) " + \\v * 16)]\n"
        " fmov x2, d\\v\n cmp x1, x2\n cinc x0, x0, ne\n"
        " ldr x1, [x16, #(" STR(PAT_V) " + \\v * 16 + 8)]\n"
        " mov x2, v\\v\\().d[1]\n cmp x1, x2\n cinc x0, x0, ne\n"
        ".endr\n"
        " ldr x1, [x16, #" STR(PAT_FLAGS) "]\n"
        " eor x1, x1, x4\n ands x1, x1, #" STR(FLAG_MASK) "\n cinc x0, x0, ne\n"
        " ldp x19, x20, [sp, #16]\n"
        " ldp x21, x22, [sp, #32]\n"
        " ldp x23, x24, [sp, #48]\n"
        " ldp x25, x26, [sp, #64]\n"
        " ldp x27, x28, [sp, #80]\n"
        " ldp d8, d9, [sp, #96]\n"
        " ldp d10, d11, [sp, #112]\n"
        " ldp d12, d13, [sp, #128]\n"
        " ldp d14, d15, [sp, #144]\n"
        " ldp x29, x30, [sp], #176\n"
        " ret\n");

#else /* AMD64 */

#define FRAME_PC(uc) ((uc)->uc_mcontext.gregs[REG_RIP])
#define FRAME_ADDRESS(uc) ((uc)->uc_mcontext.gregs[REG_RAX])
/* INT3 already reports the next instruction, and Linux has no address to give
 * for it; UD2 reports its own. */
#define TRAP_LENGTH(sig) ((sig) == SIGILL ? 2 : 0)
#define BREAK_CODE SI_KERNEL
#define BREAK_PC ((uint64_t)(uintptr_t)pv_break_at + 1)
#define BREAK_ADDRESS 0
#define UNDEFINED_CODE ILL_ILLOPN
#define PAT_REGS 15
#define PAT_VECS 16
/* The arithmetic flags, which sigreturn restores. */
#define FLAG_MASK 0x8d5
/* The MXCSR control bits: denormals, exception masks, rounding and flush. */
#define CONTROL_MASK 0xffc0u
#define CONTROL_A (0x1f80u | (3u << 13))
#define CONTROL_B (0x1f80u | (1u << 15))
#define STATUS_MASK 0u
#define STATUS_A 0u
#define STATUS_B 0u
/* SYSCALL returns in RAX and leaves the caller's RIP and flags in RCX and
 * R11; the loop reloads its number every turn and tests through RCX. */
#define LOOP_SKIP ((1ull << 0) | (1ull << 2) | (1ull << 10))

/* The pattern's registers in frame order: RAX, RBX, RCX, RDX, RSI, RDI,
 * RBP, R8-R15. */
static const int frame_register[PAT_REGS] = {REG_RAX, REG_RBX, REG_RCX, REG_RDX, REG_RSI,
                                             REG_RDI, REG_RBP, REG_R8,  REG_R9,  REG_R10,
                                             REG_R11, REG_R12, REG_R13, REG_R14, REG_R15};

/* POPFQ and PUSHFQ take their word from the stack, so the prologue puts the
 * pattern's flags in a slot of its own rather than writing below the stack
 * pointer, where a delivery could overwrite it. */
__asm__(".text\n"
        ".p2align 4\n"
        ".macro sb_enter\n"
        " push %rbx\n push %rbp\n push %r12\n push %r13\n push %r14\n push %r15\n"
        " sub $16,%rsp\n"
        " mov " STR(PAT_FLAGS) "(%rdi),%rax\n mov %rax,0(%rsp)\n"
        " stmxcsr 8(%rsp)\n"
        " lea 8(%rsp),%rax\n mov %rax," STR(PAT_SP) "(%rdi)\n"
        " movdqu " STR(PAT_V) "+0(%rdi),%xmm0\n movdqu " STR(PAT_V) "+16(%rdi),%xmm1\n"
        " movdqu " STR(PAT_V) "+32(%rdi),%xmm2\n movdqu " STR(PAT_V) "+48(%rdi),%xmm3\n"
        " movdqu " STR(PAT_V) "+64(%rdi),%xmm4\n movdqu " STR(PAT_V) "+80(%rdi),%xmm5\n"
        " movdqu " STR(PAT_V) "+96(%rdi),%xmm6\n movdqu " STR(PAT_V) "+112(%rdi),%xmm7\n"
        " movdqu " STR(PAT_V) "+128(%rdi),%xmm8\n movdqu " STR(PAT_V) "+144(%rdi),%xmm9\n"
        " movdqu " STR(PAT_V) "+160(%rdi),%xmm10\n movdqu " STR(PAT_V) "+176(%rdi),%xmm11\n"
        " movdqu " STR(PAT_V) "+192(%rdi),%xmm12\n movdqu " STR(PAT_V) "+208(%rdi),%xmm13\n"
        " movdqu " STR(PAT_V) "+224(%rdi),%xmm14\n movdqu " STR(PAT_V) "+240(%rdi),%xmm15\n"
        " ldmxcsr " STR(PAT_FPCR) "(%rdi)\n"
        " mov 8(%rdi),%rbx\n mov 16(%rdi),%rcx\n mov 24(%rdi),%rdx\n"
        " mov 32(%rdi),%rsi\n mov 48(%rdi),%rbp\n mov 56(%rdi),%r8\n"
        " mov 64(%rdi),%r9\n mov 72(%rdi),%r10\n mov 80(%rdi),%r11\n"
        " mov 88(%rdi),%r12\n mov 96(%rdi),%r13\n mov 104(%rdi),%r14\n"
        " mov 112(%rdi),%r15\n"
        " popfq\n"
        " mov 0(%rdi),%rax\n mov 40(%rdi),%rdi\n"
        ".endm\n"
        ".macro sb_leave\n"
        " ldmxcsr 0(%rsp)\n"
        " add $8,%rsp\n"
        " pop %r15\n pop %r14\n pop %r13\n pop %r12\n pop %rbp\n pop %rbx\n"
        " ret\n"
        ".endm\n"
        ".globl pv_store_site, pv_store_at\n"
        "pv_store_site:\n sb_enter\n"
        "pv_store_at: mov %rbx,(%rax)\n"
        " sb_leave\n"
        ".globl pv_load_site, pv_load_at\n"
        "pv_load_site:\n sb_enter\n"
        "pv_load_at: mov (%rax),%rbx\n"
        /* After the fault; RBX is nobody's witness from here on. */
        " mov %rbx,pv_result(%rip)\n"
        " sb_leave\n"
        ".globl pv_break_site, pv_break_at\n"
        "pv_break_site:\n sb_enter\n"
        "pv_break_at: int3\n"
        " sb_leave\n"
        ".globl pv_undefined_site, pv_undefined_at\n"
        "pv_undefined_site:\n sb_enter\n"
        "pv_undefined_at: ud2\n"
        " sb_leave\n"
        /* As on ARM64. LOOP and JRCXZ leave the flags alone. */
        ".globl pv_spin_site, pv_spin_loop, pv_spin_yielded, pv_spin_end\n"
        "pv_spin_site:\n sb_enter\n"
        "pv_spin_loop:\n"
        " movl $1,pv_spin_live(%rip)\n"
        "1: mov $24,%eax\n"
        " syscall\n"
        "pv_spin_yielded:\n"
        " mov $" STR(SPIN_BLOCKS) ",%ecx\n"
        "2: loop 2b\n"
        " mov pv_spin_flag(%rip),%ecx\n"
        " jrcxz 1b\n"
        "pv_spin_end:\n"
        " sb_leave\n");

static void capture(ucontext_t *uc, struct pattern *seen)
{
    const greg_t *g = uc->uc_mcontext.gregs;
    const fpregset_t vectors = uc->uc_mcontext.fpregs;
    require(vectors);
    memset(seen, 0, sizeof(*seen));
    for (int i = 0; i < PAT_REGS; i++)
        seen->x[i] = (uint64_t)g[frame_register[i]];
    seen->pc = (uint64_t)g[REG_RIP];
    seen->sp = (uint64_t)g[REG_RSP];
    seen->flags = (uint64_t)g[REG_EFL];
    seen->fpcr = vectors->mxcsr;
    memcpy(seen->v, vectors->_xmm, sizeof(seen->v[0]) * PAT_VECS);
}

static void rewrite(ucontext_t *uc, const struct pattern *to)
{
    greg_t *g = uc->uc_mcontext.gregs;
    const fpregset_t vectors = uc->uc_mcontext.fpregs;
    require(vectors);
    for (int i = 0; i < PAT_REGS; i++)
        g[frame_register[i]] = (greg_t)to->x[i];
    g[REG_RIP] = (greg_t)to->pc;
    g[REG_RSP] = (greg_t)to->sp;
    g[REG_EFL] = (greg_t)(((uint64_t)g[REG_EFL] & ~(uint64_t)FLAG_MASK) |
                          (to->flags & FLAG_MASK));
    vectors->mxcsr = (uint32_t)to->fpcr;
    memcpy(vectors->_xmm, to->v, sizeof(to->v[0]) * PAT_VECS);
}

__asm__(".text\n"
        ".p2align 4\n"
        ".globl pv_landing\n"
        "pv_landing:\n"
        " pushfq\n"
        " sub $824,%rsp\n"
        " mov %rax,0(%rsp)\n mov %rbx,8(%rsp)\n mov %rcx,16(%rsp)\n mov %rdx,24(%rsp)\n"
        " mov %rsi,32(%rsp)\n mov %rdi,40(%rsp)\n mov %rbp,48(%rsp)\n mov %r8,56(%rsp)\n"
        " mov %r9,64(%rsp)\n mov %r10,72(%rsp)\n mov %r11,80(%rsp)\n mov %r12,88(%rsp)\n"
        " mov %r13,96(%rsp)\n mov %r14,104(%rsp)\n mov %r15,112(%rsp)\n"
        " lea 832(%rsp),%rax\n mov %rax," STR(PAT_SP) "(%rsp)\n"
        " mov 824(%rsp),%rax\n mov %rax," STR(PAT_FLAGS) "(%rsp)\n"
        " movq $0," STR(PAT_FPCR) "(%rsp)\n stmxcsr " STR(PAT_FPCR) "(%rsp)\n"
        " movdqu %xmm0," STR(PAT_V) "+0(%rsp)\n movdqu %xmm1," STR(PAT_V) "+16(%rsp)\n"
        " movdqu %xmm2," STR(PAT_V) "+32(%rsp)\n movdqu %xmm3," STR(PAT_V) "+48(%rsp)\n"
        " movdqu %xmm4," STR(PAT_V) "+64(%rsp)\n movdqu %xmm5," STR(PAT_V) "+80(%rsp)\n"
        " movdqu %xmm6," STR(PAT_V) "+96(%rsp)\n movdqu %xmm7," STR(PAT_V) "+112(%rsp)\n"
        " movdqu %xmm8," STR(PAT_V) "+128(%rsp)\n movdqu %xmm9," STR(PAT_V) "+144(%rsp)\n"
        " movdqu %xmm10," STR(PAT_V) "+160(%rsp)\n movdqu %xmm11," STR(PAT_V) "+176(%rsp)\n"
        " movdqu %xmm12," STR(PAT_V) "+192(%rsp)\n movdqu %xmm13," STR(PAT_V) "+208(%rsp)\n"
        " movdqu %xmm14," STR(PAT_V) "+224(%rsp)\n movdqu %xmm15," STR(PAT_V) "+240(%rsp)\n"
        " mov %rsp,%rdi\n"
        " call pv_landed\n"
        " ud2\n");

/* The registers Linux must preserve across a self-directed signal: the
 * callee-saved set, the argument registers the call does not use and
 * XMM8-XMM15. RAX, RCX and R11 belong to SYSCALL. */
__asm__(".text\n"
        ".p2align 4\n"
        ".globl pv_canary_kill, pv_canary_at\n"
        "pv_canary_kill:\n"
        " push %rbx\n push %rbp\n push %r12\n push %r13\n push %r14\n push %r15\n"
        " sub $32,%rsp\n"
        " mov %rdi,8(%rsp)\n"
        " mov %rdi,%rax\n"
        " mov %rsi,%rdi\n mov %rdx,%rsi\n mov %rcx,%rdx\n"
        " mov " STR(PAT_FLAGS) "(%rax),%rcx\n mov %rcx,0(%rsp)\n"
        " mov 8(%rax),%rbx\n mov 48(%rax),%rbp\n mov 56(%rax),%r8\n"
        " mov 64(%rax),%r9\n mov 72(%rax),%r10\n mov 88(%rax),%r12\n"
        " mov 96(%rax),%r13\n mov 104(%rax),%r14\n mov 112(%rax),%r15\n"
        " movdqu " STR(PAT_V) "+128(%rax),%xmm8\n movdqu " STR(PAT_V) "+144(%rax),%xmm9\n"
        " movdqu " STR(PAT_V) "+160(%rax),%xmm10\n movdqu " STR(PAT_V) "+176(%rax),%xmm11\n"
        " movdqu " STR(PAT_V) "+192(%rax),%xmm12\n movdqu " STR(PAT_V) "+208(%rax),%xmm13\n"
        " movdqu " STR(PAT_V) "+224(%rax),%xmm14\n movdqu " STR(PAT_V) "+240(%rax),%xmm15\n"
        " popfq\n"
        " mov $234,%eax\n"
        " syscall\n"
        "pv_canary_at:\n"
        " pushfq\n"
        " mov 8(%rsp),%rax\n"
        " xor %edi,%edi\n"
        " cmp 8(%rax),%rbx\n setne %cl\n movzbl %cl,%ecx\n add %rcx,%rdi\n"
        " cmp 48(%rax),%rbp\n setne %cl\n movzbl %cl,%ecx\n add %rcx,%rdi\n"
        " cmp 56(%rax),%r8\n setne %cl\n movzbl %cl,%ecx\n add %rcx,%rdi\n"
        " cmp 64(%rax),%r9\n setne %cl\n movzbl %cl,%ecx\n add %rcx,%rdi\n"
        " cmp 72(%rax),%r10\n setne %cl\n movzbl %cl,%ecx\n add %rcx,%rdi\n"
        " cmp 88(%rax),%r12\n setne %cl\n movzbl %cl,%ecx\n add %rcx,%rdi\n"
        " cmp 96(%rax),%r13\n setne %cl\n movzbl %cl,%ecx\n add %rcx,%rdi\n"
        " cmp 104(%rax),%r14\n setne %cl\n movzbl %cl,%ecx\n add %rcx,%rdi\n"
        " cmp 112(%rax),%r15\n setne %cl\n movzbl %cl,%ecx\n add %rcx,%rdi\n"
        ".irp v, 8, 9, 10, 11, 12, 13, 14, 15\n"
        " movq %xmm\\v,%rcx\n cmp " STR(PAT_V) "+(\\v * 16)(%rax),%rcx\n setne %cl\n"
        " movzbl %cl,%ecx\n add %rcx,%rdi\n"
        " movhlps %xmm\\v,%xmm0\n movq %xmm0,%rcx\n"
        " cmp " STR(PAT_V) "+(\\v * 16 + 8)(%rax),%rcx\n setne %cl\n"
        " movzbl %cl,%ecx\n add %rcx,%rdi\n"
        ".endr\n"
        " pop %rcx\n"
        " xor " STR(PAT_FLAGS) "(%rax),%rcx\n and $" STR(FLAG_MASK) ",%ecx\n"
        " setne %cl\n movzbl %cl,%ecx\n lea (%rdi,%rcx),%rax\n"
        /* POPFQ took eight of the thirty-two bytes reserved above. */
        " add $24,%rsp\n"
        " pop %r15\n pop %r14\n pop %r13\n pop %r12\n pop %rbp\n pop %rbx\n"
        " ret\n");

#endif

extern void pv_store_site(struct pattern *);
extern void pv_load_site(struct pattern *);
extern void pv_break_site(struct pattern *);
extern void pv_undefined_site(struct pattern *);
extern void pv_spin_site(struct pattern *);
extern const char pv_store_at[], pv_load_at[], pv_break_at[], pv_undefined_at[];
extern const char pv_spin_loop[], pv_spin_yielded[], pv_spin_end[];
extern long pv_canary_kill(const struct pattern *, long, long, long);
extern const char pv_canary_at[];
extern const char pv_landing[];

static void fill_pattern(struct pattern *p, uint64_t tag)
{
    memset(p, 0, sizeof(*p));
    for (int i = 0; i < PAT_REGS; i++)
        p->x[i] = (next_value() & ~0xffull) | (uint64_t)i | (tag << 56);
    for (int i = 0; i < PAT_VECS; i++)
        p->v[i] = ((__uint128_t)next_value() << 64) | next_value();
#if defined(__aarch64__)
    p->flags = (next_value() & 15) << 28;
#else
    /* Bit one is reserved and reads as one. */
    p->flags = 2 | (next_value() & FLAG_MASK);
#endif
    p->fpcr = CONTROL_A;
    p->fpsr = STATUS_A;
}

/* What a frame or a resumed thread got wrong, printed with each failure. */
enum {
    WRONG_PC = 1 << 0,
    WRONG_SP = 1 << 1,
    WRONG_FLAGS = 1 << 2,
    WRONG_REGISTERS = 1 << 3,
    WRONG_VECTORS = 1 << 4,
    WRONG_CONTROL = 1 << 5,
    WRONG_SIGINFO = 1 << 6,
    WRONG_STACK = 1 << 7,
    WRONG_RESUME = 1 << 8,
};

/* `skip` names the registers a shape uses for itself. A wanted PC of zero is
 * anywhere in the loop, which a translated address never is. */
static int state_wrong(const struct pattern *seen, const struct pattern *want, uint64_t skip)
{
    int wrong = 0;
    if (want->pc ? seen->pc != want->pc
                 : seen->pc < (uint64_t)(uintptr_t)pv_spin_loop ||
                     seen->pc >= (uint64_t)(uintptr_t)pv_spin_end)
        wrong |= WRONG_PC;
    if (seen->sp != want->sp)
        wrong |= WRONG_SP;
    if ((seen->flags ^ want->flags) & FLAG_MASK)
        wrong |= WRONG_FLAGS;
    for (int i = 0; i < PAT_REGS; i++)
        if (!(skip >> i & 1) && seen->x[i] != want->x[i])
            wrong |= WRONG_REGISTERS;
    for (int i = 0; i < PAT_VECS; i++)
        if (seen->v[i] != want->v[i])
            wrong |= WRONG_VECTORS;
    if (((seen->fpcr ^ want->fpcr) & CONTROL_MASK) ||
        ((seen->fpsr ^ want->fpsr) & STATUS_MASK))
        wrong |= WRONG_CONTROL;
    return wrong;
}

static char alternate_memory[256 * 1024] __attribute__((aligned(16)));
static const stack_t alternate_stack = {
    .ss_sp = alternate_memory,
    .ss_flags = 0,
    .ss_size = sizeof(alternate_memory),
};
static const stack_t no_stack = {.ss_sp = NULL, .ss_flags = SS_DISABLE, .ss_size = 0};

static int on_alternate(uintptr_t sp)
{
    return sp >= (uintptr_t)alternate_memory &&
        sp < (uintptr_t)alternate_memory + sizeof(alternate_memory);
}

static void handle(int sig, void (*handler)(int, siginfo_t *, void *), int flags)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = handler;
    action.sa_flags = SA_SIGINFO | flags;
    sigemptyset(&action.sa_mask);
    require(!sigaction(sig, &action, NULL));
}

/* ---- The sibling that interrupts the loop, one signal in flight at a time.
 * Nothing is resent: a standard signal would merge with a pending one. */
static pid_t main_thread;
static pthread_t sender;
static volatile uint32_t acknowledged;

static void acknowledge(void)
{
    __atomic_add_fetch(&acknowledged, 1, __ATOMIC_RELEASE);
    futex_wake(&acknowledged);
}

static void *send_signals(void *argument)
{
    const uint32_t wanted = (uint32_t)(uintptr_t)argument;
    while (!__atomic_load_n(&pv_spin_live, __ATOMIC_ACQUIRE))
        sched_yield();
    for (uint32_t sent = 0; sent < wanted; sent++) {
        require(!syscall(SYS_tgkill, getpid(), main_thread, SIGUSR1));
        futex_wait_while(&acknowledged, sent);
    }
    __atomic_store_n(&pv_spin_flag, 1, __ATOMIC_RELEASE);
    return NULL;
}

/* The caller joins the sender: a rewriting handler never returns here. */
static void spin(struct pattern *pattern, uint32_t signals)
{
    pv_spin_flag = pv_spin_live = 0;
    acknowledged = 0;
    require(!pthread_create(&sender, NULL, send_signals, (void *)(uintptr_t)signals));
    pv_spin_site(pattern);
}

/* ---- A timer that expires while the loop computes. Each expiry arms the next,
 * so one signal is in flight at a time. */
static timer_t timer;

static void arm(long nanoseconds)
{
    const struct itimerspec once = {.it_value = {.tv_nsec = nanoseconds}};
    require(!timer_settime(timer, 0, &once, NULL));
}

static void spin_on_timer(struct pattern *pattern)
{
    struct sigevent event;
    memset(&event, 0, sizeof(event));
    event.sigev_notify = SIGEV_SIGNAL;
    event.sigev_signo = SIGUSR1;
    event.sigev_value.sival_ptr = &timer;
    require(!timer_create(CLOCK_MONOTONIC, &event, &timer));
    pv_spin_flag = pv_spin_live = 0;
    /* A thousand charges of guest time, where reaching the loop takes tens. */
    arm(1000000);
    pv_spin_site(pattern);
    require(!timer_delete(timer));
}

/* ---- Frame contents at delivery. */
#define FRAME_ROUNDS 3
#define STORM_SIGNALS 24

struct shape {
    const char *name;
    void (*site)(struct pattern *);
    uint64_t pc;
    int signo, code;
    uint64_t address;
    /* Where a repaired access goes instead; without one, step over a trap. */
    volatile uint64_t *repair;
};

static struct {
    const struct shape *shape;
    struct pattern want;
    int alternate, deliveries, computing, wrong;
} delivery;

static void frame_handler(int sig, siginfo_t *info, void *context)
{
    const struct shape *shape = delivery.shape;
    const int asynchronous = !shape->pc;
    ucontext_t *uc = context;
    volatile char here = 0;
    struct pattern seen;
    capture(uc, &seen);
    int wrong = state_wrong(&seen, &delivery.want, asynchronous ? LOOP_SKIP : 0);
    if (sig != shape->signo || info->si_code != shape->code ||
        (shape->code == SI_TIMER ? info->si_value.sival_ptr != &timer
             : asynchronous      ? info->si_pid != getpid()
                                 : (uint64_t)(uintptr_t)info->si_addr != shape->address))
        wrong |= WRONG_SIGINFO;
    /* The saved stack describes the registration, never SS_ONSTACK. */
    if (delivery.alternate != on_alternate((uintptr_t)&here) ||
        (delivery.alternate ? uc->uc_stack.ss_sp != alternate_stack.ss_sp ||
                 uc->uc_stack.ss_size != alternate_stack.ss_size || uc->uc_stack.ss_flags
                            : uc->uc_stack.ss_flags != SS_DISABLE))
        wrong |= WRONG_STACK;
    delivery.wrong |= wrong;
    delivery.deliveries++;
    delivery.computing += seen.pc != (uint64_t)(uintptr_t)pv_spin_yielded;
    if (shape->code == SI_TIMER) {
        /* Shorter than the loop's stretch, and varied so the expiries do not
         * keep step with its turns. */
        if (delivery.deliveries < STORM_SIGNALS)
            arm(5000 + 1000 * (delivery.deliveries % 16));
        else
            pv_spin_flag = 1;
    } else if (asynchronous)
        acknowledge();
    else if (shape->repair)
        /* A repair that did not reach the application would fault again. */
        FRAME_ADDRESS(uc) = (__typeof__(FRAME_ADDRESS(uc)))(uintptr_t)shape->repair;
    else
        FRAME_PC(uc) += TRAP_LENGTH(sig);
}

static volatile uint64_t load_source;

static void frame(const struct shape *shape, int alternate)
{
    const int rounds = shape->pc ? FRAME_ROUNDS : 1;
    const int deliveries = shape->pc ? 1 : STORM_SIGNALS;
    int passes = 0;
    char label[96];
    snprintf(label, sizeof(label), "the frame of %s%s", shape->name,
             alternate ? " on an alternate stack" : "");
    for (int round = 0; round < rounds; round++) {
        struct pattern *want = &delivery.want;
        memset(&delivery, 0, sizeof(delivery));
        delivery.shape = shape;
        delivery.alternate = alternate;
        fill_pattern(want, 0x46);
        want->pc = shape->pc;
        load_source = next_value();
        pv_result = 0;
        if (shape->repair)
            want->x[0] = shape->address;
        if (shape->pc) {
            shape->site(want);
        } else if (shape->code == SI_TIMER) {
            spin_on_timer(want);
        } else {
            spin(want, STORM_SIGNALS);
            require(!pthread_join(sender, NULL));
        }
        if (shape->repair &&
            pv_result != (shape->repair == &load_source ? load_source : want->x[1]))
            delivery.wrong |= WRONG_RESUME;
        if (!delivery.wrong && delivery.deliveries == deliveries)
            passes++;
        else
            fprintf(stderr, "signals %s wrong=%#x deliveries=%d\n", label, delivery.wrong,
                    delivery.deliveries);
    }
    check(label, passes == rounds);
    if (shape->code == SI_TIMER)
        /* Twice, so that compute is still charged after a signal returns. */
        check("a timer expires in translated code, not only at a system call",
              !sb_active || delivery.computing > 1);
}

static void frames(void)
{
    char *pages = mmap(NULL, 3 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(pages != MAP_FAILED && !munmap(pages + 4096, 4096) &&
            !mprotect(pages + 2 * 4096, 4096, PROT_READ));
    const uint64_t unmapped = (uint64_t)(uintptr_t)pages + 4096;
    const uint64_t undefined = (uint64_t)(uintptr_t)pv_undefined_at;
    const struct shape shapes[] = {
        {"an unmapped store", pv_store_site, (uint64_t)(uintptr_t)pv_store_at, SIGSEGV,
         SEGV_MAPERR, unmapped + 16, &pv_result},
        {"an unmapped load", pv_load_site, (uint64_t)(uintptr_t)pv_load_at, SIGSEGV,
         SEGV_MAPERR, unmapped + 32, &load_source},
        {"a read-only store", pv_store_site, (uint64_t)(uintptr_t)pv_store_at, SIGSEGV,
         SEGV_ACCERR, unmapped + 4096 + 24, &pv_result},
        {"a breakpoint", pv_break_site, BREAK_PC, SIGTRAP, BREAK_CODE, BREAK_ADDRESS, NULL},
        {"an undefined instruction", pv_undefined_site, undefined, SIGILL, UNDEFINED_CODE,
         undefined, NULL},
        {"a sibling thread's signal", pv_spin_site, 0, SIGUSR1, SI_TKILL, 0, NULL},
        {"a timer's signal", pv_spin_site, 0, SIGUSR1, SI_TIMER, 0, NULL},
    };
    for (int alternate = 0; alternate < 2; alternate++) {
        require(!sigaltstack(alternate ? &alternate_stack : &no_stack, NULL));
        for (size_t i = 0; i < sizeof(shapes) / sizeof(shapes[0]); i++) {
            handle(shapes[i].signo, frame_handler, alternate ? SA_ONSTACK : 0);
            frame(&shapes[i], alternate);
            require(signal(shapes[i].signo, SIG_DFL) != SIG_ERR);
        }
    }
    require(!sigaltstack(&no_stack, NULL) && !munmap(pages, 4096) &&
            !munmap(pages + 2 * 4096, 4096));
}

/* ---- Handler-side context rewrite. */
#define REWRITE_ROUNDS 8

static struct {
    struct pattern from, to;
    int asynchronous, alternate, captured, frame_wrong, resume_wrong;
} rewriting;

static sigjmp_buf rewrite_return;
static char rewrite_stack[128 * 1024] __attribute__((aligned(16)));
static uint32_t original_control;

/* Entered from the landing pad with the state the application resumed with. */
void pv_landed(struct pattern *resumed);
void pv_landed(struct pattern *resumed)
{
    resumed->pc = (uint64_t)(uintptr_t)pv_landing;
    rewriting.resume_wrong = state_wrong(resumed, &rewriting.to, 0);
#if defined(__aarch64__)
    __asm__ volatile("msr fpcr, %0\n msr fpsr, xzr" ::"r"((uint64_t)original_control)
                     : "memory");
#else
    __asm__ volatile("ldmxcsr %0" ::"m"(original_control) : "memory");
#endif
    siglongjmp(rewrite_return, 1);
}

static void rewrite_handler(int sig, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    volatile char here = 0;
    struct pattern seen;
    (void)sig;
    (void)info;
    capture(uc, &seen);
    rewriting.frame_wrong =
        state_wrong(&seen, &rewriting.from, rewriting.asynchronous ? LOOP_SKIP : 0);
    if (rewriting.alternate != on_alternate((uintptr_t)&here))
        rewriting.frame_wrong |= WRONG_STACK;
    rewriting.captured++;
    rewrite(uc, &rewriting.to);
    if (rewriting.asynchronous)
        acknowledge();
}

static void rewrites(void)
{
    static const char *const mode_name[3] = {
        "a breakpoint", "a breakpoint on an alternate stack", "an asynchronous signal"};
    /* Static, because siglongjmp comes back into the loop below. */
    static int mode, round, framed, resumed;
#if defined(__aarch64__)
    uint64_t control;
    __asm__ volatile("mrs %0, fpcr" : "=r"(control));
    original_control = (uint32_t)control;
#else
    __asm__ volatile("stmxcsr %0" : "=m"(original_control));
#endif
    for (mode = 0; mode < 3; mode++) {
        framed = resumed = 0;
        for (round = 0; round < REWRITE_ROUNDS; round++) {
            memset(&rewriting, 0, sizeof(rewriting));
            rewriting.alternate = mode == 1;
            rewriting.asynchronous = mode == 2;
            rewriting.resume_wrong = WRONG_RESUME;
            require(!sigaltstack(rewriting.alternate ? &alternate_stack : &no_stack, NULL));
            handle(rewriting.asynchronous ? SIGUSR1 : SIGTRAP, rewrite_handler,
                   rewriting.alternate ? SA_ONSTACK : 0);
            fill_pattern(&rewriting.from, 0x41);
            rewriting.from.pc = rewriting.asynchronous ? 0 : BREAK_PC;
            fill_pattern(&rewriting.to, 0x42);
            rewriting.to.pc = (uint64_t)(uintptr_t)pv_landing;
            rewriting.to.sp = (uint64_t)(uintptr_t)(rewrite_stack + sizeof(rewrite_stack));
            rewriting.to.fpcr = CONTROL_B;
            rewriting.to.fpsr = STATUS_B;
            if (!sigsetjmp(rewrite_return, 1)) {
                /* Either returns only if the rewrite was lost, which leaves
                 * the resume marked wrong. */
                if (rewriting.asynchronous)
                    spin(&rewriting.from, 1);
                else
                    pv_break_site(&rewriting.from);
            }
            if (rewriting.asynchronous)
                require(!pthread_join(sender, NULL));
            framed += rewriting.captured == 1 && !rewriting.frame_wrong;
            resumed += !rewriting.resume_wrong;
            if (rewriting.frame_wrong || rewriting.resume_wrong)
                fprintf(stderr, "signals rewrite mode %d round %d: frame=%#x resume=%#x\n",
                        mode, round, rewriting.frame_wrong, rewriting.resume_wrong);
        }
        char label[112];
        snprintf(label, sizeof(label), "the frame of %s before its rewrite", mode_name[mode]);
        check(label, framed == REWRITE_ROUNDS);
        snprintf(label, sizeof(label), "a rewrite through %s reaches the application",
                 mode_name[mode]);
        check(label, resumed == REWRITE_ROUNDS);
    }
    require(!sigaltstack(&no_stack, NULL));
}

/* ---- Deep nesting on the thread stack and on an alternate stack. */
#define NEST_DEPTH 50
#define NEST_ALTERNATE 10
#define NEST_ROUNDS 40

static struct {
    int depth, alternate_depth, use_alternate;
    long levels, alternate_levels;
    long canary, pc, siginfo, stack, alternate_stack, flag;
    uintptr_t sp[NEST_DEPTH + 1], alternate_sp[NEST_ALTERNATE + 1];
} nest;
static struct pattern nest_canaries[NEST_DEPTH + NEST_ALTERNATE + 1];

static void nest_raise(int level, int sig)
{
    /* One statement each: `+=` across the call may read the accumulator
     * before a nested level writes it. */
    const long bad = pv_canary_kill(&nest_canaries[level], getpid(), main_thread, sig);
    nest.canary += bad;
}

static void nest_frame(int sig, const siginfo_t *info, const ucontext_t *uc)
{
    nest.pc += (uint64_t)FRAME_PC(uc) != (uint64_t)(uintptr_t)pv_canary_at;
    nest.siginfo += info->si_signo != sig || info->si_code != SI_TKILL ||
        info->si_pid != getpid();
}

static void nest_handler(int sig, siginfo_t *info, void *context)
{
    volatile char here = 0;
    const int level = ++nest.depth;
    nest.levels++;
    nest.sp[level] = (uintptr_t)&here;
    nest.stack += on_alternate(nest.sp[level]) ||
        (level > 1 && nest.sp[level] >= nest.sp[level - 1]);
    nest_frame(sig, info, context);
    if (level < NEST_DEPTH)
        nest_raise(level, SIGUSR1);
    else if (nest.use_alternate)
        nest_raise(level, SIGUSR2);
    nest.depth--;
}

static void nest_alternate_handler(int sig, siginfo_t *info, void *context)
{
    const ucontext_t *uc = context;
    volatile char here = 0;
    stack_t current;
    const int level = ++nest.alternate_depth;
    nest.alternate_levels++;
    nest.alternate_sp[level] = (uintptr_t)&here;
    nest.alternate_stack += !on_alternate(nest.alternate_sp[level]) ||
        (level > 1 && nest.alternate_sp[level] >= nest.alternate_sp[level - 1]) ||
        uc->uc_stack.ss_sp != alternate_stack.ss_sp ||
        uc->uc_stack.ss_size != alternate_stack.ss_size || uc->uc_stack.ss_flags;
    /* Linux decides this from the stack pointer it sees at the system call. */
    require(!sigaltstack(NULL, &current));
    nest.flag += current.ss_flags != SS_ONSTACK;
    nest_frame(sig, info, uc);
    if (level < NEST_ALTERNATE)
        nest_raise(NEST_DEPTH + level, SIGUSR2);
    nest.alternate_depth--;
}

static void nesting(void)
{
    int unwound = 0;
    for (size_t i = 0; i < sizeof(nest_canaries) / sizeof(nest_canaries[0]); i++)
        fill_pattern(&nest_canaries[i], 0x4e);
    require(!sigaltstack(&alternate_stack, NULL));
    handle(SIGUSR1, nest_handler, SA_NODEFER);
    handle(SIGUSR2, nest_alternate_handler, SA_NODEFER | SA_ONSTACK);
    for (int round = 0; round < NEST_ROUNDS; round++) {
        nest.use_alternate = round & 1;
        nest_raise(0, SIGUSR1);
        unwound += !nest.depth && !nest.alternate_depth;
    }
    require(!sigaltstack(&no_stack, NULL));

    check("every nested level on the thread stack ran",
          nest.levels == NEST_ROUNDS * NEST_DEPTH);
    check("every nested level on the alternate stack ran",
          nest.alternate_levels == NEST_ROUNDS / 2 * NEST_ALTERNATE);
    check("every nested level returned", unwound == NEST_ROUNDS);
    check("canaries survive every nested delivery", !nest.canary);
    check("every nested frame resumes after its own system call", !nest.pc);
    check("every nested frame carries the sender's siginfo", !nest.siginfo);
    check("nested thread stacks only descend", !nest.stack);
    check("nested alternate stacks descend and report the registration",
          !nest.alternate_stack);
    check("sigaltstack reports SS_ONSTACK inside an alternate handler", !nest.flag);
    if (nest.canary || nest.pc || nest.siginfo || nest.stack || nest.alternate_stack ||
        nest.flag)
        fprintf(stderr,
                "signals nesting canary=%ld pc=%ld siginfo=%ld stack=%ld alternate=%ld "
                "flag=%ld\n",
                nest.canary, nest.pc, nest.siginfo, nest.stack, nest.alternate_stack,
                nest.flag);
}

/* ---- siglongjmp out of a fault handler, abandoning its frame. */
#define JUMP_ROUNDS 400

static sigjmp_buf jump_buffer;

static void jump_handler(int sig, siginfo_t *info, void *context)
{
    (void)info;
    (void)context;
    siglongjmp(jump_buffer, sig);
}

static void jumps(void)
{
    static int round, caught;
    handle(SIGSEGV, jump_handler, 0);
    for (round = 0; round < JUMP_ROUNDS; round++) {
        if (!sigsetjmp(jump_buffer, 1))
            *(volatile int *)(uintptr_t)(16 + (round & 7) * 8) = 1;
        else
            caught++;
    }
    require(signal(SIGSEGV, SIG_DFL) != SIG_ERR);
    check("siglongjmp leaves every fault handler", caught == JUMP_ROUNDS);
}

int main(void)
{
    main_thread = (pid_t)syscall(SYS_gettid);
    sb_begin();

    frames();
    rewrites();
    nesting();
    jumps();
    return sb_end();
}
