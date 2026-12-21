/* Signal frames, deep nesting and alternate stacks.
 *
 * The translator runs the application's instructions from a private cache,
 * so Linux must never see a translated address or a borrowed register in a
 * signal frame: the kernel recovers the thread to its logical PC and the
 * application's own registers before Linux builds the frame, and re-enters
 * translated code from rt_sigreturn at the right place with the credit
 * restored. This fixture checks that contract from the application's side.
 *
 * Frame contents at delivery. A site loads a full pattern -- every general
 * register including the ones the translator reserves, the condition flags,
 * all vector registers and the floating-point control and status words --
 * records its own stack pointer and then faults, or spins until a sibling
 * interrupts it. The handler folds the whole frame into one signature per
 * delivery and every predicate must hold. Kinds: an unmapped store, a load
 * from an unmapped page, a store to a read-only page, a breakpoint and an
 * undefined instruction, each with and without an alternate stack; and
 * asynchronous delivery from a sibling thread and from a pipe-driven
 * sender. A self-directed signal is checked through the canary routine the
 * nesting cases use.
 *
 * Handler-side rewrite. The handler replaces the PC, the general registers,
 * the flags, the vector registers and the signal mask in the frame; a
 * landing pad records what the application actually resumed with.
 *
 * Deep nesting. Same-signal nesting with SA_NODEFER to a fixed depth on the
 * thread stack, and from the deepest level a second family nesting on an
 * alternate stack down to a legacy handler. Each level checks its canaries,
 * the frame's PC and siginfo, that stacks only descend, the blocked mask,
 * SS_ONSTACK, and that the kernel refuses to move the alternate stack it is
 * running on.
 *
 * Masks and stacks. sa_mask, SA_NODEFER, SA_RESETHAND auto-disarm with the
 * saved context intact, an SS_AUTODISARM alternate stack restored on return
 * and used again, siglongjmp out of a handler, and swapcontext round trips
 * where the C library has them: musl does not, so the AMD64 build reports
 * that one as a skip.
 *
 * Left out: DWARF unwinding through a frame; AVX and wider state in the
 * AMD64 XSAVE area, of which only the SSE registers and MXCSR are checked;
 * and SIGBUS from a misaligned access, which neither architecture reliably
 * raises -- an AMD64 load does not fault at all and FEAT_LSE2 lets ARM64
 * acquire and exclusive accesses go unaligned. A misaligned instruction
 * fetch, which does fault, belongs to the transitions fixture.
 *
 * The fixture checks itself and prints one result line, so the same binary
 * at period 0 (no translation), period 1 and period 97 must print identical
 * bytes; the readiness marker before the metered work is there for the
 * host's mid-run checkpoint. The statistics prctl is the counter oracle: it
 * must refuse an untranslated run and report growing compiled blocks and
 * debits in a translated one.
 *
 * No timing is involved. The loop publishes its own readiness from its
 * first instruction and a sender waits for that before its first signal,
 * keeps one signal in flight and waits for the handler's acknowledgement
 * before the next; the loop yields, so one guest CPU runs both. Every
 * delivery is therefore the loop's, and an asynchronous frame is required
 * to name an address inside the loop -- which a translated address never
 * is -- so a cache address is a failure rather than an early signal. The
 * rewrite case sends one signal and waits for the handler's own record,
 * because that handler leaves through the landing pad instead of
 * returning to the loop. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>
#if defined(__aarch64__)
#include "dynamic.h"
/* hits, misses, compilations, resets, charges, ..., debits, undefined. */
#define STAT_COMPILED 2
#define STAT_DEBITS 14
#else
#include "amd64.h"
#define SB_STATS SB_AMD64_STATS
#define SB_STATS_BYTES SB_AMD64_STATS_BYTES
/* charges, compiled, hits, links, resets, draws, pieces, debits. */
#define STAT_COMPILED 1
#define STAT_DEBITS 7
#endif

#ifndef SS_AUTODISARM
#define SS_AUTODISARM (1U << 31)
#endif

#define STR_(x) #x
#define STR(x) STR_(x)

static int failures, checks;
static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "SIGNALS FAIL %s\n", what);
        failures++;
    }
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test) do { if (!(test)) { \
    fprintf(stderr, "signals prerequisite at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

static uint64_t stats_values[SB_STATS_BYTES / 8];
static int stats(void)
{
    int rc = prctl(SB_STATS, stats_values, sizeof(stats_values), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

/* The fixture's own stream, so every period draws the same patterns. */
static uint64_t stream = 0x9e3779b97f4a7c15ull;
static uint64_t next_value(void)
{
    stream ^= stream << 13;
    stream ^= stream >> 7;
    stream ^= stream << 17;
    return stream;
}

#define SIGBIT(s) (1ull << ((s) - 1))

/* The kernel's own view of the blocked mask: the C library hides the
 * signals it reserves for itself from sigprocmask. */
static uint64_t blocked_mask(void)
{
    uint64_t mask = 0;
    require(!syscall(SYS_rt_sigprocmask, SIG_BLOCK, NULL, &mask, 8));
    return mask;
}

static pid_t this_thread(void)
{
    return (pid_t)syscall(SYS_gettid);
}

static void futex_wake(volatile uint32_t *word)
{
    syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
}

static void futex_wait_while(volatile uint32_t *word, uint32_t value)
{
    while (__atomic_load_n(word, __ATOMIC_ACQUIRE) == value)
        syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, value, NULL, NULL, 0);
}

/* ---- The register pattern a site loads and a handler reads back.
 *
 * The assembly below addresses this by byte offset, so the layout is fixed
 * here and asserted once. */
#define PAT_SP 248
#define PAT_FLAGS 256
#define PAT_FPCR 264
#define PAT_FPSR 272
#define PAT_V 288
#define PAT_BYTES 800

struct pattern {
    uint64_t x[31];
    uint64_t sp;
    uint64_t flags;
    uint64_t fpcr, fpsr;
    uint64_t reserved;
    __uint128_t v[32];
};

_Static_assert(offsetof(struct pattern, sp) == PAT_SP, "pattern sp");
_Static_assert(offsetof(struct pattern, flags) == PAT_FLAGS, "pattern flags");
_Static_assert(offsetof(struct pattern, fpcr) == PAT_FPCR, "pattern fpcr");
_Static_assert(offsetof(struct pattern, fpsr) == PAT_FPSR, "pattern fpsr");
_Static_assert(offsetof(struct pattern, v) == PAT_V, "pattern vectors");
_Static_assert(sizeof(struct pattern) == PAT_BYTES, "pattern size");

/* Everything a handler reads out of one frame, in architecture-neutral
 * form. The general registers are indexed as in the pattern. */
struct frame {
    uint64_t pc, sp, flags, fpcr, fpsr;
    uint64_t x[31];
    __uint128_t v[32];
    int vector;
};

/* Predicate bits, all of which must hold for every delivery. */
enum {
    F_SIGNO = 1u << 0,
    F_CODE = 1u << 1,
    F_PC = 1u << 2,
    F_SP = 1u << 3,
    F_FLAGS = 1u << 4,
    F_REGS = 1u << 5,
    F_RECORD = 1u << 6,
    F_VECTORS = 1u << 7,
    F_CONTROL = 1u << 8,
    F_PAYLOAD = 1u << 9,
    F_STACK = 1u << 10,
    F_ONSTACK = 1u << 11,
    F_MASK = 1u << 12,
    F_SAVED = 1u << 13,
    F_RESUMED = 1u << 14,
    F_ALL = (1u << 15) - 1,
};

/* The loop the asynchronous cases spin in reads a flag through this, and
 * publishes its own readiness through pv_spin_live from inside the range
 * every delivery is then judged against. A repaired load leaves what it
 * finally read in pv_loaded. */
volatile int pv_spin_flag;
volatile int pv_spin_live;
volatile uint64_t pv_loaded;

#if defined(__aarch64__)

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

#define PV_FPSIMD_MAGIC 0x46508001u
#define PV_EXTRA_MAGIC 0x45585401u

struct record {
    uint32_t magic, size;
};
struct fpsimd_record {
    struct record head;
    uint32_t fpsr, fpcr;
    __uint128_t v[32];
};

/* Load the pattern, record the stack pointer, run one shape and come back.
 * Every site shares the prologue, so the frame a handler sees differs only
 * in the instruction that raised the signal. The pattern's X0 carries the
 * address a faulting shape uses; the second argument is only read by the
 * spin loop, which keeps it on the stack. */
__asm__(".text\n"
        ".p2align 2\n"
        ".macro sb_enter\n"
        " sub sp, sp, #208\n"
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
        " stp x0, x1, [sp, #160]\n"
        " mrs x9, fpcr\n str x9, [sp, #176]\n"
        " mrs x9, fpsr\n str x9, [sp, #184]\n"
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
        " ldr x9, [sp, #176]\n msr fpcr, x9\n"
        " ldr x9, [sp, #184]\n msr fpsr, x9\n"
        " ldr x0, [sp, #160]\n"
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
        " add sp, sp, #208\n"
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
        " adrp x10, pv_loaded\n add x10, x10, #:lo12:pv_loaded\n str x9, [x10]\n"
        " sb_leave\n"
        ".globl pv_break_site, pv_break_at\n"
        "pv_break_site:\n sb_enter\n"
        "pv_break_at: brk #0x7\n"
        " sb_leave\n"
        ".globl pv_undefined_site, pv_undefined_at\n"
        "pv_undefined_site:\n sb_enter\n"
        "pv_undefined_at: .inst 0x00000000\n"
        " sb_leave\n"
        /* The loop publishes its readiness from its own first instruction,
         * so every delivery after that belongs to it. It yields, so one CPU
         * runs the sender too, and reloads the flag address from the stack
         * because a system call returns in X0. The padding gives an
         * interrupt many addresses to land on inside one logical block. */
        ".globl pv_spin_site, pv_spin_loop, pv_spin_end\n"
        "pv_spin_site:\n sb_enter\n"
        "pv_spin_loop:\n"
        " adrp x0, pv_spin_live\n add x0, x0, #:lo12:pv_spin_live\n"
        " mov x8, #1\n stlr w8, [x0]\n"
        " mov x8, #124\n"
        "1: svc #0\n"
        " ldr x0, [sp, #168]\n"
        " .rept 48\n nop\n .endr\n"
        " ldr w0, [x0]\n"
        " cbz w0, 1b\n"
        "pv_spin_end:\n"
        " sb_leave\n");

extern void pv_store_site(struct pattern *, void *);
extern void pv_load_site(struct pattern *, void *);
extern void pv_break_site(struct pattern *, void *);
extern void pv_undefined_site(struct pattern *, void *);
extern void pv_spin_site(struct pattern *, void *);
extern char pv_store_at[], pv_load_at[], pv_break_at[], pv_undefined_at[];
extern char pv_spin_loop[], pv_spin_end[];

static uint64_t frame_pc(const ucontext_t *uc)
{
    return uc->uc_mcontext.pc;
}

static void capture(const ucontext_t *uc, struct frame *f)
{
    const mcontext_t *m = &uc->uc_mcontext;
    memset(f, 0, sizeof(*f));
    f->pc = m->pc;
    f->sp = m->sp;
    f->flags = m->pstate;
    memcpy(f->x, (const void *)m->regs, sizeof(f->x));
    /* Walk the frame's records; the vector state sits in the extra area the
     * kernel points at if the reserved space ever runs out. */
    const unsigned char *p = (const unsigned char *)m->__reserved;
    size_t limit = sizeof(m->__reserved), offset = 0;
    for (int step = 0; step < 32; step++) {
        if (offset + sizeof(struct record) > limit)
            break;
        const struct record *head = (const struct record *)(p + offset);
        if (!head->magic && !head->size)
            break;
        if (head->size < sizeof(struct record) || head->size % 16 ||
            offset + head->size > limit)
            break;
        if (head->magic == PV_FPSIMD_MAGIC && head->size >= sizeof(struct fpsimd_record)) {
            const struct fpsimd_record *r = (const struct fpsimd_record *)head;
            memcpy(f->v, r->v, sizeof(f->v));
            f->fpcr = r->fpcr;
            f->fpsr = r->fpsr;
            f->vector = 1;
        } else if (head->magic == PV_EXTRA_MAGIC) {
            const struct {
                struct record head;
                uint64_t data;
                uint32_t size, reserved[3];
            } *extra = (const void *)head;
            p = (const unsigned char *)(uintptr_t)extra->data;
            limit = extra->size;
            offset = 0;
            continue;
        }
        offset += head->size;
    }
}

/* Overwrite the frame so the application resumes elsewhere with different
 * registers. The masks say which of them change. */
static void rewrite(ucontext_t *uc, const struct pattern *to, uint32_t regs, uint32_t vecs,
                    uint64_t pc, uint64_t sp)
{
    mcontext_t *m = &uc->uc_mcontext;
    unsigned char *p = (unsigned char *)m->__reserved;
    size_t limit = sizeof(m->__reserved), offset = 0;
    for (int step = 0; step < 32; step++) {
        if (offset + sizeof(struct record) > limit)
            break;
        struct record *head = (struct record *)(p + offset);
        if (!head->magic && !head->size)
            break;
        if (head->size < sizeof(struct record) || head->size % 16 ||
            offset + head->size > limit)
            break;
        if (head->magic == PV_FPSIMD_MAGIC && head->size >= sizeof(struct fpsimd_record)) {
            struct fpsimd_record *r = (struct fpsimd_record *)head;
            for (int i = 0; i < PAT_VECS; i++)
                if (vecs >> i & 1)
                    r->v[i] = to->v[i];
            r->fpcr = (r->fpcr & ~CONTROL_MASK) | CONTROL_B;
            r->fpsr = (r->fpsr & ~STATUS_MASK) | STATUS_B;
            break;
        }
        offset += head->size;
    }
    for (int i = 0; i < PAT_REGS; i++)
        if (regs >> i & 1)
            m->regs[i] = to->x[i];
    m->pstate = (m->pstate & ~(uint64_t)FLAG_MASK) | (to->flags & FLAG_MASK);
    m->sp = sp;
    m->pc = pc;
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
        " sub $32,%rsp\n"
        " mov %rdi,8(%rsp)\n mov %rsi,16(%rsp)\n"
        " mov " STR(PAT_FLAGS) "(%rdi),%rax\n mov %rax,0(%rsp)\n"
        " stmxcsr 24(%rsp)\n"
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
        " ldmxcsr 16(%rsp)\n"
        " mov 0(%rsp),%rdi\n"
        " add $24,%rsp\n"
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
        " mov %rbx,pv_loaded(%rip)\n"
        " sb_leave\n"
        ".globl pv_break_site, pv_break_at\n"
        "pv_break_site:\n sb_enter\n"
        "pv_break_at: int3\n"
        " sb_leave\n"
        ".globl pv_undefined_site, pv_undefined_at\n"
        "pv_undefined_site:\n sb_enter\n"
        "pv_undefined_at: ud2\n"
        " sb_leave\n"
        /* The loop publishes its readiness from its own first instruction,
         * so every delivery after that belongs to it. JRCXZ leaves the
         * flags alone, so the pattern's own flags stay live while it
         * waits. */
        ".globl pv_spin_site, pv_spin_loop, pv_spin_end\n"
        "pv_spin_site:\n sb_enter\n"
        "pv_spin_loop:\n"
        " movl $1,pv_spin_live(%rip)\n"
        "1: mov $24,%eax\n"
        " syscall\n"
        " mov pv_spin_flag(%rip),%ecx\n"
        " .rept 48\n nop\n .endr\n"
        " jrcxz 1b\n"
        "pv_spin_end:\n"
        " sb_leave\n");

extern void pv_store_site(struct pattern *, void *);
extern void pv_load_site(struct pattern *, void *);
extern void pv_break_site(struct pattern *, void *);
extern void pv_undefined_site(struct pattern *, void *);
extern void pv_spin_site(struct pattern *, void *);
extern char pv_store_at[], pv_load_at[], pv_break_at[], pv_undefined_at[];
extern char pv_spin_loop[], pv_spin_end[];

static uint64_t frame_pc(const ucontext_t *uc)
{
    return (uint64_t)uc->uc_mcontext.gregs[REG_RIP];
}

static void capture(const ucontext_t *uc, struct frame *f)
{
    const greg_t *g = uc->uc_mcontext.gregs;
    memset(f, 0, sizeof(*f));
    f->pc = (uint64_t)g[REG_RIP];
    f->sp = (uint64_t)g[REG_RSP];
    f->flags = (uint64_t)g[REG_EFL];
    for (int i = 0; i < PAT_REGS; i++)
        f->x[i] = (uint64_t)g[frame_register[i]];
    /* glibc names the record and musl only the pointer. */
    const fpregset_t fp = uc->uc_mcontext.fpregs;
    if (fp) {
        memcpy(f->v, fp->_xmm, sizeof(f->v[0]) * PAT_VECS);
        f->fpcr = fp->mxcsr;
        f->vector = 1;
    }
}

static void rewrite(ucontext_t *uc, const struct pattern *to, uint32_t regs, uint32_t vecs,
                    uint64_t pc, uint64_t sp)
{
    greg_t *g = uc->uc_mcontext.gregs;
    const fpregset_t fp = uc->uc_mcontext.fpregs;
    if (fp) {
        for (int i = 0; i < PAT_VECS; i++)
            if (vecs >> i & 1)
                memcpy(&fp->_xmm[i], &to->v[i], sizeof(to->v[i]));
        fp->mxcsr = (fp->mxcsr & ~CONTROL_MASK) | CONTROL_B;
    }
    for (int i = 0; i < PAT_REGS; i++)
        if (regs >> i & 1)
            g[frame_register[i]] = (greg_t)to->x[i];
    g[REG_EFL] =
        (greg_t)(((uint64_t)g[REG_EFL] & ~(uint64_t)FLAG_MASK) | (to->flags & FLAG_MASK));
    g[REG_RSP] = (greg_t)sp;
    g[REG_RIP] = (greg_t)pc;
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

extern long pv_canary_kill(const struct pattern *, long, long, long);
extern char pv_canary_at[];
extern void pv_landing(void);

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

/* How many of the frame's registers differ from the pattern, ignoring the
 * ones a shape is allowed to use for itself. */
static int register_mismatch(const struct frame *f, const struct pattern *p, uint64_t skip)
{
    int bad = 0;
    for (int i = 0; i < PAT_REGS; i++)
        if (!(skip >> i & 1) && f->x[i] != p->x[i])
            bad++;
    return bad;
}

static int vector_mismatch(const struct frame *f, const struct pattern *p)
{
    int bad = 0;
    for (int i = 0; i < PAT_VECS; i++)
        if (f->v[i] != p->v[i])
            bad++;
    return bad;
}

static char alternate_memory[256 * 1024] __attribute__((aligned(16)));
static const stack_t alternate_stack = {
    .ss_sp = alternate_memory,
    .ss_flags = 0,
    .ss_size = sizeof(alternate_memory),
};
static const stack_t no_stack = {.ss_sp = NULL, .ss_flags = SS_DISABLE, .ss_size = 0};
static const struct sigaction default_action = {.sa_handler = SIG_DFL};

static int on_alternate(uintptr_t sp)
{
    return sp >= (uintptr_t)alternate_memory &&
        sp < (uintptr_t)alternate_memory + sizeof(alternate_memory);
}

/* ---- Frame contents at delivery. One shape at a time: the driver arms a
 * kind, runs its site and the handler folds the frame into a signature. */
enum kind {
    KIND_MAPERR,
    KIND_LOAD,
    KIND_ACCERR,
    KIND_BREAK,
    KIND_UNDEFINED,
    KIND_SIBLING,
    KIND_PIPE,
    KIND_KINDS,
};

static const char *const kind_name[KIND_KINDS] = {
    "unmapped store",
    "unmapped load",
    "read-only store",
    "breakpoint",
    "undefined instruction",
    "sibling thread's signal",
    "pipe-driven sender's signal",
};

static struct {
    struct pattern pattern;
    uint64_t site, address, repair, base_mask, handler_mask;
    int alternate, kind, signo, code, deliveries;
    uint32_t signature;
} shape;

static int request_pipe[2], acknowledge_pipe[2];
static volatile uint32_t storm_acked;
static pid_t spin_target;

static uint32_t frame_signature(int sig, const siginfo_t *info, const ucontext_t *uc,
                                const struct frame *f, uintptr_t here)
{
    const struct pattern *p = &shape.pattern;
    const int asynchronous = shape.kind >= KIND_SIBLING;
    uint32_t bits = 0;
    if (sig == shape.signo)
        bits |= F_SIGNO;
    if (info->si_code == shape.code)
        bits |= F_CODE;
    /* An asynchronous delivery lands wherever the loop happened to be; a
     * translated address is never one of those. */
    if (asynchronous ? (f->pc >= (uint64_t)(uintptr_t)pv_spin_loop &&
                        f->pc < (uint64_t)(uintptr_t)pv_spin_end)
                     : f->pc == shape.site)
        bits |= F_PC;
    if (f->sp == p->sp)
        bits |= F_SP;
    if ((f->flags & FLAG_MASK) == (p->flags & FLAG_MASK))
        bits |= F_FLAGS;
    if (!register_mismatch(f, p, asynchronous ? LOOP_SKIP : 0))
        bits |= F_REGS;
    if (f->vector)
        bits |= F_RECORD;
    if (!vector_mismatch(f, p))
        bits |= F_VECTORS;
    if ((f->fpcr & CONTROL_MASK) == (p->fpcr & CONTROL_MASK) &&
        (f->fpsr & STATUS_MASK) == (p->fpsr & STATUS_MASK))
        bits |= F_CONTROL;
    if (asynchronous ? info->si_pid == getpid() && info->si_uid == getuid()
                     : (uint64_t)(uintptr_t)info->si_addr == shape.address)
        bits |= F_PAYLOAD;
    /* The saved stack describes the registration, never SS_ONSTACK. */
    if (shape.alternate ? uc->uc_stack.ss_sp == alternate_stack.ss_sp &&
                uc->uc_stack.ss_size == alternate_stack.ss_size &&
                uc->uc_stack.ss_flags == 0
                        : uc->uc_stack.ss_flags == SS_DISABLE)
        bits |= F_STACK;
    if (shape.alternate == on_alternate(here))
        bits |= F_ONSTACK;
    if (blocked_mask() == shape.handler_mask)
        bits |= F_MASK;
    uint64_t saved = 0;
    memcpy(&saved, &uc->uc_sigmask, sizeof(saved));
    if (saved == shape.base_mask)
        bits |= F_SAVED;
    return bits;
}

static void frame_handler(int sig, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    volatile char here = 0;
    const int saved = errno;
    struct frame f;
    capture(uc, &f);
    if (shape.kind >= KIND_SIBLING) {
        /* The loop published its readiness before the sender's first send,
         * and the sender keeps one signal in flight until the loop is told
         * to stop, so every delivery here belongs to the loop and a PC that
         * is not the loop's is a translated address, not an early one. */
        shape.deliveries++;
        shape.signature &= frame_signature(sig, info, uc, &f, (uintptr_t)&here);
        if (shape.kind == KIND_PIPE) {
            const char byte = 1;
            if (write(acknowledge_pipe[1], &byte, 1) != 1)
                _exit(94);
        } else {
            __atomic_add_fetch(&storm_acked, 1, __ATOMIC_RELEASE);
            futex_wake(&storm_acked);
        }
        errno = saved;
        return;
    }
    shape.deliveries++;
    shape.signature &= frame_signature(sig, info, uc, &f, (uintptr_t)&here);
    if (shape.repair) {
        /* Repair the register the retried access needs; a rewrite that did
         * not reach the application would fault again at the same address. */
#if defined(__aarch64__)
        uc->uc_mcontext.regs[0] = shape.repair;
#else
        uc->uc_mcontext.gregs[REG_RAX] = (greg_t)shape.repair;
#endif
    } else {
#if defined(__aarch64__)
        uc->uc_mcontext.pc += 4;
#else
        /* INT3 already reports the next instruction; UD2 does not. */
        if (sig == SIGILL)
            uc->uc_mcontext.gregs[REG_RIP] += 2;
#endif
    }
    errno = saved;
}

/* One signal in flight at a time: send, then block until the handler has
 * acknowledged it. Nothing waits on time, nothing is resent -- a standard
 * signal would merge with a pending one -- and the loop under test yields,
 * so one CPU runs both threads. */
static void await_loop(void)
{
    /* Positive readiness: the loop stores it from its own first
     * instruction, and yielding hands the one CPU over until it does. */
    while (!__atomic_load_n(&pv_spin_live, __ATOMIC_ACQUIRE))
        sched_yield();
}

static void *tgkill_sender(void *argument)
{
    const long wanted = (long)(intptr_t)argument;
    await_loop();
    for (long sent = 0; sent < wanted; sent++) {
        require(!syscall(SYS_tgkill, getpid(), spin_target, SIGUSR1));
        futex_wait_while(&storm_acked, (uint32_t)sent);
    }
    __atomic_store_n(&pv_spin_flag, 1, __ATOMIC_RELEASE);
    return NULL;
}

/* The same handshake over descriptors: one request byte in, one signal, one
 * acknowledgement byte back out. */
static void *pipe_sender(void *argument)
{
    const long wanted = (long)(intptr_t)argument;
    await_loop();
    for (long sent = 0; sent < wanted; sent++) {
        char byte;
        require(read(request_pipe[0], &byte, 1) == 1);
        require(!syscall(SYS_tgkill, getpid(), spin_target, SIGUSR1));
        require(read(acknowledge_pipe[0], &byte, 1) == 1);
    }
    __atomic_store_n(&pv_spin_flag, 1, __ATOMIC_RELEASE);
    return NULL;
}

/* The rewrite case sends one signal into the ready loop and waits for the
 * handler's own record, because the handler leaves through the landing pad
 * rather than back into the loop. */
static volatile uint32_t rewrite_captured;

static void *rewrite_tgkill_sender(void *argument)
{
    (void)argument;
    await_loop();
    require(!syscall(SYS_tgkill, getpid(), spin_target, SIGUSR1));
    while (!__atomic_load_n(&rewrite_captured, __ATOMIC_ACQUIRE))
        sched_yield();
    /* The handler normally leaves through the landing pad, but release the
     * loop anyway so a resume back into it ends in a verdict, not a wait. */
    __atomic_store_n(&pv_spin_flag, 1, __ATOMIC_RELEASE);
    return NULL;
}

#define FRAME_ROUNDS 3
#define STORM_SIGNALS 24
#define PIPE_SIGNALS 16

static void frames(void)
{
    char *pages = mmap(NULL, 3 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(pages != MAP_FAILED);
    require(!munmap(pages + 4096, 4096));
    require(!mprotect(pages + 2 * 4096, 4096, PROT_READ));
    static uint64_t target[4] __attribute__((aligned(16)));
    const int signals[] = {SIGSEGV, SIGBUS, SIGTRAP, SIGILL, SIGUSR1};
    const uint64_t extra = SIGBIT(SIGUSR2);
    sigset_t base;
    sigemptyset(&base);
    sigaddset(&base, SIGUSR2);
    spin_target = this_thread();

    for (int armed = 0; armed < 2; armed++) {
        require(!sigaltstack(armed ? &alternate_stack : &no_stack, NULL));
        struct sigaction action;
        memset(&action, 0, sizeof(action));
        action.sa_sigaction = frame_handler;
        action.sa_flags = SA_SIGINFO | (armed ? SA_ONSTACK : 0);
        sigemptyset(&action.sa_mask);
        for (size_t i = 0; i < sizeof(signals) / sizeof(signals[0]); i++)
            require(!sigaction(signals[i], &action, NULL));

        for (int kind = 0; kind < KIND_KINDS; kind++) {
            const int rounds = kind >= KIND_SIBLING ? 1 : FRAME_ROUNDS;
            int passes = 0;
            for (int round = 0; round < rounds; round++) {
                sigset_t previous;
                memset(&shape, 0, sizeof(shape));
                shape.kind = kind;
                shape.signature = F_ALL;
                shape.alternate = armed;
                shape.base_mask = extra;
                fill_pattern(&shape.pattern, (uint64_t)(kind + 1));
                switch (kind) {
                case KIND_MAPERR:
                    shape.signo = SIGSEGV;
                    shape.code = SEGV_MAPERR;
                    shape.site = (uint64_t)(uintptr_t)pv_store_at;
                    shape.address = (uint64_t)(uintptr_t)(pages + 4096 + 16);
                    shape.repair = (uint64_t)(uintptr_t)target;
                    break;
                case KIND_LOAD:
                    shape.signo = SIGSEGV;
                    shape.code = SEGV_MAPERR;
                    shape.site = (uint64_t)(uintptr_t)pv_load_at;
                    shape.address = (uint64_t)(uintptr_t)(pages + 4096 + 32);
                    shape.repair = (uint64_t)(uintptr_t)target;
                    break;
                case KIND_ACCERR:
                    shape.signo = SIGSEGV;
                    shape.code = SEGV_ACCERR;
                    shape.site = (uint64_t)(uintptr_t)pv_store_at;
                    shape.address = (uint64_t)(uintptr_t)(pages + 2 * 4096 + 24);
                    shape.repair = (uint64_t)(uintptr_t)target;
                    break;
                case KIND_BREAK:
                    shape.signo = SIGTRAP;
#if defined(__aarch64__)
                    shape.code = TRAP_BRKPT;
                    shape.site = (uint64_t)(uintptr_t)pv_break_at;
                    shape.address = shape.site;
#else
                    /* force_sig has no address to report for INT3, and the
                     * trap reports the following instruction. */
                    shape.code = SI_KERNEL;
                    shape.site = (uint64_t)(uintptr_t)pv_break_at + 1;
                    shape.address = 0;
#endif
                    break;
                case KIND_UNDEFINED:
                    shape.signo = SIGILL;
#if defined(__aarch64__)
                    shape.code = ILL_ILLOPC;
#else
                    shape.code = ILL_ILLOPN;
#endif
                    shape.site = (uint64_t)(uintptr_t)pv_undefined_at;
                    shape.address = shape.site;
                    break;
                default:
                    shape.signo = SIGUSR1;
                    shape.code = SI_TKILL;
                    break;
                }
                if (kind <= KIND_ACCERR)
                    shape.pattern.x[0] = shape.address;
                shape.handler_mask = shape.base_mask | SIGBIT(shape.signo);
                require(!sigprocmask(SIG_SETMASK, &base, &previous));
                switch (kind) {
                case KIND_MAPERR:
                case KIND_ACCERR:
                    target[0] = 0;
                    pv_store_site(&shape.pattern, NULL);
                    if (target[0] == shape.pattern.x[1])
                        shape.signature |= F_RESUMED;
                    break;
                case KIND_LOAD:
                    target[0] = 0x100d100d100d100dull;
                    pv_loaded = 0;
                    pv_load_site(&shape.pattern, NULL);
                    if (pv_loaded == target[0])
                        shape.signature |= F_RESUMED;
                    break;
                case KIND_BREAK:
                    pv_break_site(&shape.pattern, NULL);
                    shape.signature |= F_RESUMED;
                    break;
                case KIND_UNDEFINED:
                    pv_undefined_site(&shape.pattern, NULL);
                    shape.signature |= F_RESUMED;
                    break;
                case KIND_SIBLING: {
                    pthread_t sender;
                    shape.pattern.x[0] = (uint64_t)(uintptr_t)&pv_spin_flag;
                    pv_spin_flag = 0;
                    pv_spin_live = 0;
                    storm_acked = 0;
                    require(!pthread_create(&sender, NULL, tgkill_sender,
                                            (void *)(intptr_t)STORM_SIGNALS));
                    pv_spin_site(&shape.pattern, (void *)&pv_spin_flag);
                    require(!pthread_join(sender, NULL));
                    if (storm_acked == STORM_SIGNALS)
                        shape.signature |= F_RESUMED;
                    break;
                }
                default: {
                    pthread_t sender;
                    shape.pattern.x[0] = (uint64_t)(uintptr_t)&pv_spin_flag;
                    pv_spin_flag = 0;
                    pv_spin_live = 0;
                    require(!pipe2(request_pipe, 0) && !pipe2(acknowledge_pipe, 0));
                    require(!pthread_create(&sender, NULL, pipe_sender,
                                            (void *)(intptr_t)PIPE_SIGNALS));
                    for (int i = 0; i < PIPE_SIGNALS; i++) {
                        const char byte = 1;
                        require(write(request_pipe[1], &byte, 1) == 1);
                    }
                    pv_spin_site(&shape.pattern, (void *)&pv_spin_flag);
                    require(!pthread_join(sender, NULL));
                    shape.signature |= F_RESUMED;
                    for (int i = 0; i < 2; i++)
                        require(!close(request_pipe[i]) && !close(acknowledge_pipe[i]));
                    break;
                }
                }
                require(!sigprocmask(SIG_SETMASK, &previous, NULL));
                const int wanted = kind == KIND_SIBLING  ? STORM_SIGNALS
                    : kind == KIND_PIPE                              ? PIPE_SIGNALS
                                                                     : 1;
                passes += shape.signature == F_ALL && shape.deliveries == wanted;
                if (shape.signature != F_ALL || shape.deliveries != wanted)
                    fprintf(stderr, "signals frame %s%s signature %#x deliveries %d\n",
                            kind_name[kind], armed ? " on an alternate stack" : "",
                            shape.signature, shape.deliveries);
            }
            char label[96];
            snprintf(label, sizeof(label), "the frame of a %s%s", kind_name[kind],
                     armed ? " on an alternate stack" : "");
            check(label, passes == rounds);
        }
        for (size_t i = 0; i < sizeof(signals) / sizeof(signals[0]); i++)
            require(!sigaction(signals[i], &default_action, NULL));
    }
    require(!sigaltstack(&no_stack, NULL));
    require(!munmap(pages, 4096) && !munmap(pages + 2 * 4096, 4096));
}

/* ---- Handler-side context rewrite. The handler replaces the frame's PC,
 * stack pointer, registers, flags, vector registers and mask; the landing
 * pad records what the application resumed with. */
#define REWRITE_ROUNDS 8

static struct {
    struct pattern from, to, seen;
    uint64_t top, mask_in_landing, site;
    uint32_t registers, vectors;
    int captured, mode, armed;
    long mismatch;
} rewriting;

static sigjmp_buf rewrite_return;
static char rewrite_stack[128 * 1024] __attribute__((aligned(16)));
static uint64_t original_control;
static pthread_t rewrite_sender;

void pv_landed(struct pattern *recorded);
void pv_landed(struct pattern *recorded)
{
    memcpy(&rewriting.seen, recorded, sizeof(rewriting.seen));
    rewriting.mask_in_landing = blocked_mask();
#if defined(__aarch64__)
    __asm__ volatile("msr fpcr, %0\n msr fpsr, xzr" ::"r"(original_control) : "memory");
#else
    __asm__ volatile("ldmxcsr %0" ::"m"(original_control) : "memory");
#endif
    siglongjmp(rewrite_return, 1);
}

static void rewrite_handler(int sig, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    volatile char here = 0;
    struct frame f;
    (void)info;
    (void)sig;
    capture(uc, &f);
    const int asynchronous = rewriting.mode == 2;
    if (rewriting.captured)
        return;
    long bad = 0;
    /* The loop is ready, so a PC that is not the loop's is a translated
     * address. Record it and go on: refusing to record would leave the
     * sender waiting for an acknowledgement that never comes. */
    if (asynchronous)
        bad += f.pc < (uint64_t)(uintptr_t)pv_spin_loop ||
            f.pc >= (uint64_t)(uintptr_t)pv_spin_end;
    else
        bad += f.pc != rewriting.site;
    bad += register_mismatch(&f, &rewriting.from, asynchronous ? LOOP_SKIP : 0);
    bad += vector_mismatch(&f, &rewriting.from);
    bad += (f.flags & FLAG_MASK) != (rewriting.from.flags & FLAG_MASK);
    bad += f.sp != rewriting.from.sp;
    bad += !f.vector;
    bad += rewriting.armed != on_alternate((uintptr_t)&here);
    rewriting.mismatch = bad;
    rewriting.captured++;
    __atomic_store_n(&rewrite_captured, 1, __ATOMIC_RELEASE);
    sigaddset(&uc->uc_sigmask, SIGUSR2);
    rewrite(uc, &rewriting.to, rewriting.registers, rewriting.vectors,
            (uint64_t)(uintptr_t)pv_landing, rewriting.top);
}

static const char *const rewrite_mode[3] = {"a breakpoint",
                                            "a breakpoint on an alternate stack",
                                            "an asynchronous signal"};

static void rewrites(void)
{
    rewriting.top = ((uintptr_t)rewrite_stack + sizeof(rewrite_stack)) & ~(uintptr_t)15;
    original_control = 0;
#if defined(__aarch64__)
    __asm__ volatile("mrs %0, fpcr" : "=r"(original_control));
#else
    __asm__ volatile("stmxcsr %0" : "=m"(original_control));
#endif
    spin_target = this_thread();
    for (volatile int mode = 0; mode < 3; mode++) {
        const int armed = mode == 1;
        volatile long captured = 0, restored = 0, masked = 0;
        require(!sigaltstack(armed ? &alternate_stack : &no_stack, NULL));
        struct sigaction action;
        memset(&action, 0, sizeof(action));
        action.sa_sigaction = rewrite_handler;
        action.sa_flags = SA_SIGINFO | (armed ? SA_ONSTACK : 0);
        sigemptyset(&action.sa_mask);
        require(!sigaction(SIGTRAP, &action, NULL) && !sigaction(SIGUSR1, &action, NULL));
        for (volatile int round = 0; round < REWRITE_ROUNDS; round++) {
            fill_pattern(&rewriting.from, 0x41);
            fill_pattern(&rewriting.to, 0x42);
            rewriting.registers = (uint32_t)next_value() & ((1u << PAT_REGS) - 1);
            rewriting.vectors = (uint32_t)next_value();
            rewriting.mode = mode;
            rewriting.armed = armed;
            rewriting.captured = 0;
            rewriting.mismatch = -1;
            rewriting.mask_in_landing = 0;
            memset(&rewriting.seen, 0, sizeof(rewriting.seen));
            rewriting.site = (uint64_t)(uintptr_t)pv_break_at;
#if !defined(__aarch64__)
            rewriting.site += 1;
#endif
            if (!sigsetjmp(rewrite_return, 1)) {
                if (mode == 2) {
                    rewriting.from.x[0] = (uint64_t)(uintptr_t)&pv_spin_flag;
                    pv_spin_flag = 0;
                    pv_spin_live = 0;
                    rewrite_captured = 0;
                    require(!pthread_create(&rewrite_sender, NULL, rewrite_tgkill_sender,
                                            NULL));
                    pv_spin_site(&rewriting.from, (void *)&pv_spin_flag);
                    require(!pthread_join(rewrite_sender, NULL));
                } else {
                    pv_break_site(&rewriting.from, NULL);
                }
                /* Only reached if the handler resumed the application where
                 * it was, which the counts below then report. */
                continue;
            }
            if (mode == 2)
                require(!pthread_join(rewrite_sender, NULL));
            captured += rewriting.captured == 1 && rewriting.mismatch == 0;
            long bad = 0;
            for (int i = 0; i < PAT_REGS; i++) {
                const int chosen = rewriting.registers >> i & 1;
                const int scratch = mode == 2 && (LOOP_SKIP >> i & 1);
                if (scratch && !chosen)
                    continue;
                bad += rewriting.seen.x[i] !=
                    (chosen ? rewriting.to.x[i] : rewriting.from.x[i]);
            }
            for (int i = 0; i < PAT_VECS; i++)
                bad += rewriting.seen.v[i] != ((rewriting.vectors >> i & 1)
                                                   ? rewriting.to.v[i]
                                                   : rewriting.from.v[i]);
            bad += (rewriting.seen.flags & FLAG_MASK) != (rewriting.to.flags & FLAG_MASK);
            bad += rewriting.seen.sp != rewriting.top;
            bad += (rewriting.seen.fpcr & CONTROL_MASK) != CONTROL_B;
            bad += (rewriting.seen.fpsr & STATUS_MASK) != STATUS_B;
            restored += bad == 0;
            masked += (rewriting.mask_in_landing & SIGBIT(SIGUSR2)) != 0;
            if (bad || rewriting.mismatch)
                fprintf(stderr, "signals rewrite mode %d round %d: captured %ld, resumed %ld\n",
                        mode, round, rewriting.mismatch, bad);
        }
        char label[112];
        snprintf(label, sizeof(label), "the frame of %s holds the application's state",
                 rewrite_mode[mode]);
        check(label, captured == REWRITE_ROUNDS);
        snprintf(label, sizeof(label), "a rewrite through %s reaches the application",
                 rewrite_mode[mode]);
        check(label, restored == REWRITE_ROUNDS);
        snprintf(label, sizeof(label), "a mask added through %s survives sigreturn",
                 rewrite_mode[mode]);
        check(label, masked == REWRITE_ROUNDS);
        require(!sigaction(SIGTRAP, &default_action, NULL));
        require(!sigaction(SIGUSR1, &default_action, NULL));
    }
    require(!sigaltstack(&no_stack, NULL));
}

/* ---- Deep nesting on the thread stack and on an alternate stack. */
#define NEST_DEPTH 50
#define NEST_ALT 10
#define NEST_ROUNDS 40
#define NEST_SPARE (SIGRTMIN + 11)
#define NEST_ALT_SIGNAL (SIGRTMIN + 2)

static pid_t nest_thread;
static uint64_t nest_base_mask;
static volatile int nest_depth, nest_alt_depth, nest_phase;
static long nest_canary, nest_pc, nest_info, nest_sp, nest_mask, nest_alt_bad, nest_alt_flag,
    nest_refused, nest_legacy, nest_legacy_bad, nest_levels, nest_alt_levels;
static uintptr_t nest_stack[NEST_DEPTH + 2], nest_alt_stack[NEST_ALT + 2];
static struct pattern nest_canaries[NEST_DEPTH + NEST_ALT + 2];

static void nest_raise(int level, int sig)
{
    const struct pattern *canaries =
        &nest_canaries[level % (int)(sizeof(nest_canaries) / sizeof(nest_canaries[0]))];
    /* One statement each: `+=` across the call may read the accumulator
     * before a nested level writes it. */
    const long bad = pv_canary_kill(canaries, getpid(), nest_thread, sig);
    nest_canary += bad;
}

static void nest_frame(int sig, const siginfo_t *info, const ucontext_t *uc)
{
    if (frame_pc(uc) != (uint64_t)(uintptr_t)pv_canary_at)
        nest_pc++;
    if (info->si_signo != sig || info->si_code != SI_TKILL || info->si_pid != getpid())
        nest_info++;
}

static void nest_handler(int sig, siginfo_t *info, void *context)
{
    const ucontext_t *uc = context;
    volatile char here = 0;
    const int level = ++nest_depth;
    nest_levels++;
    nest_stack[level] = (uintptr_t)&here;
    if ((level > 1 && nest_stack[level] >= nest_stack[level - 1]) ||
        on_alternate(nest_stack[level]))
        nest_sp++;
    nest_frame(sig, info, uc);
    /* SA_NODEFER leaves the signal itself unblocked, so only sa_mask shows,
     * and the first frame saved the mask the application had. */
    const uint64_t inside = nest_base_mask | SIGBIT(NEST_SPARE);
    uint64_t saved = 0;
    memcpy(&saved, &uc->uc_sigmask, sizeof(saved));
    if (blocked_mask() != inside || saved != (level == 1 ? nest_base_mask : inside))
        nest_mask++;
    if (level < NEST_DEPTH)
        nest_raise(level, SIGUSR1);
    else if (nest_phase)
        nest_raise(level, NEST_ALT_SIGNAL);
    nest_depth--;
}

static void nest_alt_handler(int sig, siginfo_t *info, void *context)
{
    const ucontext_t *uc = context;
    volatile char here = 0;
    const int level = ++nest_alt_depth;
    nest_alt_levels++;
    nest_alt_stack[level] = (uintptr_t)&here;
    stack_t current;
    require(!sigaltstack(NULL, &current));
    if (!on_alternate(nest_alt_stack[level]))
        nest_alt_bad++;
    if (current.ss_flags != SS_ONSTACK)
        nest_alt_flag++;
    if (level == 1) {
        /* The kernel refuses to move the stack it is running on. */
        const int saved = errno;
        stack_t again = alternate_stack;
        nest_refused += sigaltstack(&again, NULL) == -1 && errno == EPERM;
        errno = saved;
    }
    if (level > 1 && nest_alt_stack[level] >= nest_alt_stack[level - 1])
        nest_alt_bad++;
    if (uc->uc_stack.ss_sp != alternate_stack.ss_sp ||
        uc->uc_stack.ss_size != alternate_stack.ss_size || uc->uc_stack.ss_flags != 0)
        nest_alt_bad++;
    nest_frame(sig, info, uc);
    if (blocked_mask() != (nest_base_mask | SIGBIT(NEST_SPARE)))
        nest_mask++;
    if (level < NEST_ALT)
        nest_raise(NEST_DEPTH + level, NEST_ALT_SIGNAL);
    else
        nest_raise(NEST_DEPTH + NEST_ALT, SIGUSR2);
    nest_alt_depth--;
}

static void nest_legacy_handler(int sig)
{
    volatile char here = 0;
    const uintptr_t sp = (uintptr_t)&here;
    nest_legacy++;
    if (sig != SIGUSR2 || !on_alternate(sp) || sp >= nest_alt_stack[NEST_ALT] ||
        blocked_mask() != (nest_base_mask | SIGBIT(NEST_SPARE) | SIGBIT(SIGUSR2)))
        nest_legacy_bad++;
}

static void nesting(void)
{
    for (size_t i = 0; i < sizeof(nest_canaries) / sizeof(nest_canaries[0]); i++)
        fill_pattern(&nest_canaries[i], 0x4e);
    require(!sigaltstack(&alternate_stack, NULL));
    nest_thread = this_thread();
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = nest_handler;
    action.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigemptyset(&action.sa_mask);
    sigaddset(&action.sa_mask, NEST_SPARE);
    require(!sigaction(SIGUSR1, &action, NULL));
    action.sa_sigaction = nest_alt_handler;
    action.sa_flags = SA_SIGINFO | SA_NODEFER | SA_ONSTACK;
    require(!sigaction(NEST_ALT_SIGNAL, &action, NULL));
    memset(&action, 0, sizeof(action));
    action.sa_handler = nest_legacy_handler;
    action.sa_flags = SA_ONSTACK;
    sigemptyset(&action.sa_mask);
    require(!sigaction(SIGUSR2, &action, NULL));
    nest_base_mask = blocked_mask();

    long ended_clean = 0;
    for (long round = 0; round < NEST_ROUNDS; round++) {
        nest_phase = (int)(round & 1);
        nest_raise(0, SIGUSR1);
        ended_clean += blocked_mask() == nest_base_mask && !nest_depth && !nest_alt_depth;
    }
    const int restore[3] = {SIGUSR1, SIGUSR2, NEST_ALT_SIGNAL};
    for (int i = 0; i < 3; i++)
        require(!sigaction(restore[i], &default_action, NULL));
    require(!sigaltstack(&no_stack, NULL));

    const long alternates = NEST_ROUNDS / 2;
    check("every nested level on the thread stack ran",
          nest_levels == (long)NEST_ROUNDS * NEST_DEPTH);
    check("every nested level on the alternate stack ran",
          nest_alt_levels == alternates * NEST_ALT);
    check("the deepest alternate level reaches a legacy handler",
          nest_legacy == alternates && !nest_legacy_bad);
    check("canaries survive every nested delivery", !nest_canary);
    check("every nested frame resumes after its own system call", !nest_pc);
    check("every nested frame carries the sender's siginfo", !nest_info);
    check("nested thread stacks only descend", !nest_sp);
    check("nested alternate stacks descend and report the registration", !nest_alt_bad);
    check("the blocked mask is sa_mask at every nested level", !nest_mask);
    check("sigaltstack reports SS_ONSTACK inside an alternate handler", !nest_alt_flag);
    check("the kernel refuses to move the stack it runs on", nest_refused == alternates);
    check("nesting leaves the mask and the depths as it found them",
          ended_clean == NEST_ROUNDS);
    if (nest_canary || nest_pc || nest_info || nest_sp || nest_alt_bad || nest_mask ||
        nest_alt_flag || nest_legacy_bad)
        fprintf(stderr,
                "signals nesting canary %ld pc %ld info %ld sp %ld alt %ld mask %ld flag %ld "
                "legacy %ld/%ld\n",
                nest_canary, nest_pc, nest_info, nest_sp, nest_alt_bad, nest_mask,
                nest_alt_flag, nest_legacy_bad, nest_legacy);
}

/* ---- SA_RESETHAND, in a child because the second delivery is fatal. */
static volatile sig_atomic_t disarm_ran, disarm_default, disarm_blocked, disarm_pc;

static void disarm_handler(int sig, siginfo_t *info, void *context)
{
    struct sigaction current;
    (void)info;
    require(!sigaction(sig, NULL, &current));
    disarm_ran++;
    disarm_default = current.sa_handler == SIG_DFL;
    disarm_blocked = (blocked_mask() & SIGBIT(sig)) != 0;
    disarm_pc = frame_pc(context) == (uint64_t)(uintptr_t)pv_canary_at;
}

static void reset_hand(void)
{
    int report[2];
    require(!pipe2(report, 0));
    const pid_t child = fork();
    require(child >= 0);
    if (!child) {
        struct sigaction action;
        memset(&action, 0, sizeof(action));
        action.sa_sigaction = disarm_handler;
        action.sa_flags = SA_SIGINFO | SA_RESETHAND;
        sigemptyset(&action.sa_mask);
        if (sigaction(SIGUSR1, &action, NULL))
            _exit(91);
        const long bad = pv_canary_kill(&nest_canaries[0], getpid(), (long)this_thread(),
                                        SIGUSR1);
        struct sigaction after;
        if (sigaction(SIGUSR1, NULL, &after))
            _exit(92);
        const char byte = (char)((!bad) | (disarm_ran == 1) << 1 | disarm_default << 2 |
                                 disarm_blocked << 3 | (after.sa_handler == SIG_DFL) << 4 |
                                 disarm_pc << 5);
        if (write(report[1], &byte, 1) != 1)
            _exit(93);
        /* The disposition is the default now, so this one is fatal. */
        syscall(SYS_tgkill, getpid(), this_thread(), SIGUSR1);
        _exit(7);
    }
    require(!close(report[1]));
    char byte = 0;
    const int got = read(report[0], &byte, 1) == 1;
    require(!close(report[0]));
    int status = 0;
    require(waitpid(child, &status, 0) == child);
    check("SA_RESETHAND runs once, with the saved context and mask it owes",
          got && byte == 0x3f);
    check("an auto-disarmed signal takes the default action next",
          WIFSIGNALED(status) && WTERMSIG(status) == SIGUSR1);
    if (!got || byte != 0x3f)
        fprintf(stderr, "signals resethand byte %#x status %#x\n", byte, status);
}

/* ---- An SS_AUTODISARM alternate stack: disabled inside the handler, its
 * registration saved in the frame and restored on return, twice over. */
#define DISARM_ROUNDS 64

static long disarm_inside, disarm_saved, disarm_restored, disarm_onstack;
static char disarm_memory[64 * 1024] __attribute__((aligned(16)));

static void autodisarm_handler(int sig, siginfo_t *info, void *context)
{
    const ucontext_t *uc = context;
    volatile char here = 0;
    stack_t current;
    (void)sig;
    (void)info;
    require(!sigaltstack(NULL, &current));
    disarm_inside += (current.ss_flags & SS_DISABLE) != 0;
    disarm_onstack += (uintptr_t)&here >= (uintptr_t)disarm_memory &&
        (uintptr_t)&here < (uintptr_t)disarm_memory + sizeof(disarm_memory);
    disarm_saved += uc->uc_stack.ss_sp == disarm_memory &&
        uc->uc_stack.ss_size == sizeof(disarm_memory) &&
        (unsigned)uc->uc_stack.ss_flags == SS_AUTODISARM;
}

static void auto_disarm(void)
{
    const stack_t wanted = {.ss_sp = disarm_memory,
                            .ss_flags = (int)SS_AUTODISARM,
                            .ss_size = sizeof(disarm_memory)};
    require(!sigaltstack(&wanted, NULL));
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = autodisarm_handler;
    action.sa_flags = SA_SIGINFO | SA_ONSTACK;
    sigemptyset(&action.sa_mask);
    require(!sigaction(SIGUSR1, &action, NULL));
    for (long round = 0; round < DISARM_ROUNDS; round++)
        /* Twice per round: the second delivery proves the registration came
         * back, not merely that the first one disarmed it. */
        for (int twice = 0; twice < 2; twice++) {
            require(!syscall(SYS_tgkill, getpid(), this_thread(), SIGUSR1));
            stack_t current;
            require(!sigaltstack(NULL, &current));
            disarm_restored += current.ss_sp == disarm_memory &&
                current.ss_size == sizeof(disarm_memory) &&
                (unsigned)current.ss_flags == SS_AUTODISARM;
        }
    require(!sigaction(SIGUSR1, &default_action, NULL));
    require(!sigaltstack(&no_stack, NULL));
    const long deliveries = 2 * DISARM_ROUNDS;
    check("an auto-disarming stack is disabled inside its own handler",
          disarm_inside == deliveries && disarm_onstack == deliveries);
    check("the frame holds the alternate stack's registration", disarm_saved == deliveries);
    check("the registration comes back after every return", disarm_restored == deliveries);
}

/* ---- sa_mask and SA_NODEFER. */
static uint64_t mask_inside, mask_after;
static int mask_level, mask_deferred;

static void mask_handler(int sig, siginfo_t *info, void *context)
{
    (void)info;
    (void)context;
    mask_inside = blocked_mask();
    if (++mask_level == 1) {
        /* Without SA_NODEFER the signal is blocked and stays pending. */
        require(!syscall(SYS_tgkill, getpid(), this_thread(), sig));
        mask_deferred = mask_level == 1;
    }
}

static void masks(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = mask_handler;
    action.sa_flags = SA_SIGINFO;
    sigemptyset(&action.sa_mask);
    sigaddset(&action.sa_mask, SIGUSR2);
    sigaddset(&action.sa_mask, SIGTRAP);
    require(!sigaction(SIGUSR1, &action, NULL));
    const uint64_t base = blocked_mask();
    require(!syscall(SYS_tgkill, getpid(), this_thread(), SIGUSR1));
    mask_after = blocked_mask();
    require(!sigaction(SIGUSR1, &default_action, NULL));
    check("sa_mask and the signal itself are blocked in the handler",
          mask_inside == (base | SIGBIT(SIGUSR1) | SIGBIT(SIGUSR2) | SIGBIT(SIGTRAP)));
    check("the mask comes back on return", mask_after == base);
    check("a second delivery waits while the signal is blocked", mask_deferred);
    check("the deferred delivery arrives once the handler returns", mask_level == 2);
}

/* ---- siglongjmp out of a handler. */
#define JUMP_ROUNDS 400

static sigjmp_buf jump_buffer;
static uint64_t jump_mask_inside;

static void jump_handler(int sig)
{
    jump_mask_inside = blocked_mask();
    siglongjmp(jump_buffer, sig);
}

static void jumps(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = jump_handler;
    sigemptyset(&action.sa_mask);
    require(!sigaction(SIGSEGV, &action, NULL) && !sigaction(SIGBUS, &action, NULL));
    const uint64_t base = blocked_mask();
    volatile long caught = 0, restored = 0, blocked_inside = 0;
    for (volatile long round = 0; round < JUMP_ROUNDS; round++) {
        if (sigsetjmp(jump_buffer, 1) == 0) {
            volatile int *address = (volatile int *)(uintptr_t)(16 + (round & 7) * 8);
            *address = 1;
        } else {
            caught++;
            blocked_inside += (jump_mask_inside & SIGBIT(SIGSEGV)) != 0;
            restored += blocked_mask() == base;
        }
    }
    require(!sigaction(SIGSEGV, &default_action, NULL));
    require(!sigaction(SIGBUS, &default_action, NULL));
    check("siglongjmp leaves every handler", caught == JUMP_ROUNDS);
    check("the signal is blocked until siglongjmp restores the mask",
          blocked_inside == JUMP_ROUNDS && restored == JUMP_ROUNDS);
}

/* ---- swapcontext round trips, where the C library has them. */
#define CONTEXT_ROUNDS 300

#if defined(__GLIBC__)
static ucontext_t context_caller, context_body;
static char context_stack[128 * 1024];
static unsigned long context_bad, context_rounds;

static void context_entry(void)
{
    for (unsigned long round = 0; round < context_rounds; round++) {
        register unsigned long held
#if defined(__aarch64__)
            __asm__("x28")
#else
            __asm__("r12")
#endif
            = 0x12345678 + round;
        __asm__ volatile("" : "+r"(held));
        swapcontext(&context_body, &context_caller);
        /* Copy the value out of the named register immediately. */
        __asm__ volatile("" : "+r"(held));
        const unsigned long seen = held;
        context_bad += seen != 0x12345678 + round;
    }
}

static void contexts(void)
{
    context_rounds = CONTEXT_ROUNDS;
    require(!getcontext(&context_body));
    context_body.uc_stack.ss_sp = context_stack;
    context_body.uc_stack.ss_size = sizeof(context_stack);
    context_body.uc_link = &context_caller;
    makecontext(&context_body, context_entry, 0);
    for (unsigned long round = 0; round <= context_rounds; round++)
        require(!swapcontext(&context_caller, &context_body));
    check("a callee-saved register survives every swapcontext", !context_bad);
}
#else
static void contexts(void)
{
    check("this C library has no swapcontext (skipped)", 1);
}
#endif

int main(void)
{
    uint32_t settings[2] = {0};
    setbuf(stdout, NULL);
    const int fd = open("/settings", O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && read(fd, settings, sizeof(settings)) == sizeof(settings) && !close(fd));
    const int active = settings[0] != 0;
    require(stats() == active);
    const uint64_t compiled = stats_values[STAT_COMPILED], debits = stats_values[STAT_DEBITS];
    require(!active || (compiled && debits));
    puts("DYNAMIC READY");
    frames();
    rewrites();
    nesting();
    reset_hand();
    auto_disarm();
    masks();
    jumps();
    contexts();
    require(stats() == active);
    /* The counter oracle: an unarmed run would pass every check above. */
    require(!active ||
            (stats_values[STAT_COMPILED] > compiled && stats_values[STAT_DEBITS] > debits));
    if (failures) {
        fprintf(stderr, "SIGNALS failures=%d of %d\n", failures, checks);
        return 86;
    }
    printf("DYNAMIC SIGNALS %d\n", checks);
    return 0;
}
