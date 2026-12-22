/* Reserved-register transparency. The application must keep its own live
 * values in everything the translator reserves or borrows: on ARM64 the
 * registers X16 (control page), X17 (transfer target) and W18 (credit); on
 * AMD64 the general registers and the red zone it owns below RSP, since the
 * translator keeps its temporaries, branch target and credit in a separate
 * writable page instead.
 *
 * ARM64 shapes, one set per reserved register: loads and stores based on it,
 * loads into and stores of it, moves, arithmetic and address formation,
 * branches on and through it, atomics and exclusives naming it, pair and
 * writeback forms, cache maintenance, faults whose handler inspects the saved
 * register and rewrites the one the retried instruction needs, long loops, a
 * raw clone, threads sharing the cache, and an asynchronous signal while a
 * loop holds all three live. AMD64: the red zone and every general register
 * across translated transfers, RIP-relative accesses including a faulting
 * one, indirect branches through each register and through memory that
 * faults, an IRETQ that replaces the flags and RSP or cannot complete,
 * threads sharing the writable page, and the same asynchronous signal.
 *
 * No timing is involved: the signal sender waits for each acknowledgement,
 * and the loop it interrupts yields so that one guest CPU runs both without
 * the loop's charges deciding anything. */
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <ucontext.h>
#if defined(__aarch64__)
#include <sys/auxv.h>
#ifndef HWCAP_ATOMICS
#define HWCAP_ATOMICS (1 << 8)
#endif
#endif
#define SB_FIXTURE "REGISTERS"
#include "guest_translator_support.h"

#define STR_(x) #x
#define STR(x) STR_(x)

/* ---- One asynchronous signal at a time, while a loop holds the registers
 * under test live. The sender sends the next only after the handler
 * acknowledged the last, and stops the loop afterwards. Futex wakes order
 * every step. */
enum { STORM_SIGNALS = 20 };
/* The AMD64 loop releases the sender itself, so these are ordinary globals. */
volatile uint32_t storm_ready, storm_done;
static volatile uint32_t storm_acked;
static volatile uint64_t storm_bad;
static pid_t storm_target;

static void *storm_sender(void *argument)
{
    (void)argument;
    futex_wait_while(&storm_ready, 0);
    for (uint32_t sent = 0; sent < STORM_SIGNALS; sent++) {
        syscall(SYS_tgkill, getpid(), storm_target, SIGUSR2);
        futex_wait_while(&storm_acked, sent);
    }
    __atomic_store_n(&storm_done, 1, __ATOMIC_RELEASE);
    return NULL;
}

static void storm_acknowledge(void)
{
    __atomic_add_fetch(&storm_acked, 1, __ATOMIC_RELEASE);
    futex_wake(&storm_acked);
}

static pthread_t storm_start(void (*handler)(int, siginfo_t *, void *))
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = handler;
    action.sa_flags = SA_SIGINFO;
    require(!sigaction(SIGUSR2, &action, NULL));
    storm_target = (pid_t)syscall(SYS_gettid);
    pthread_t sender;
    require(!pthread_create(&sender, NULL, storm_sender, NULL));
    return sender;
}

#if defined(__aarch64__)
static uint64_t table[16] __attribute__((aligned(16))) = {
    0x1111111111111111, 0x2222222222222222, 0x3333333333333333, 0x4444444444444444,
    0x5555555555555555, 0x6666666666666666, 0x7777777777777777, 0x88888888f8888888};
static uint64_t scratch[16] __attribute__((aligned(16)));

/* Every reserved register carries one of these while a shape runs. The one
 * under test takes the shape's own input; the others must come back
 * untouched, which is where a borrowed or spilled value would show. */
#define SENT_16 0x1604160316021601ull
#define SENT_17 0x1704170317021701ull
#define SENT_18 0x1804180318021801ull
#define LOAD_RESERVED \
    "movz x16, #0x1601\n movk x16, #0x1602, lsl #16\n" \
    "movk x16, #0x1603, lsl #32\n movk x16, #0x1604, lsl #48\n" \
    "movz x17, #0x1701\n movk x17, #0x1702, lsl #16\n" \
    "movk x17, #0x1703, lsl #32\n movk x17, #0x1704, lsl #48\n" \
    "movz x18, #0x1801\n movk x18, #0x1802, lsl #16\n" \
    "movk x18, #0x1803, lsl #32\n movk x18, #0x1804, lsl #48\n"

static const uint64_t sentinel[3] = {SENT_16, SENT_17, SENT_18};

/* The registers the shape does not name came back as they went in. */
static int witnesses(const uint64_t *out, int which)
{
    for (int i = 0; i < 3; i++)
        if (i != which && out[i] != sentinel[i])
            return 0;
    return 1;
}

static int reserved(const uint64_t *out, int which, uint64_t want)
{
    return witnesses(out, which) && out[which] == want;
}

/* Runs `body` with the register under test holding `a`, x1 = b, x2 = c and
 * the other reserved registers holding their sentinels. Returns x0 and writes
 * all three reserved registers to out[0..2]. The body may use x0-x3 and
 * x5-x10, and must leave x4, x11, x12, x19-x30 and sp as it found them. */
#define RUN(SR, body, a, b, c, out)                                                 \
    __extension__({                                                                 \
        register uint64_t r0 __asm__("x0") = 0;                                     \
        register uint64_t r1 __asm__("x1") = (uint64_t)(b);                         \
        register uint64_t r2 __asm__("x2") = (uint64_t)(c);                         \
        register uint64_t r3 __asm__("x3") = (uint64_t)(a);                         \
        register uint64_t a16 __asm__("x4") = 0;                                    \
        register uint64_t a17 __asm__("x11") = 0;                                   \
        register uint64_t a18 __asm__("x12") = 0;                                   \
        __asm__ volatile(LOAD_RESERVED "mov " STR(SR) ", x3\n" body "\n"            \
                         "mov x4, x16\n mov x11, x17\n mov x12, x18\n"              \
                         : "+r"(r0), "+r"(r1), "+r"(r2), "+r"(r3), "+r"(a16),       \
                           "+r"(a17), "+r"(a18)                                     \
                         :                                                          \
                         : "x5", "x6", "x7", "x8", "x9", "x10", "x16", "x17",       \
                           "x18", "cc", "memory", "v0", "v1");                      \
        (out)[0] = a16;                                                             \
        (out)[1] = a17;                                                             \
        (out)[2] = a18;                                                             \
        r0;                                                                         \
    })

/* The faulting instruction records its own address, so each shape needs no
 * exported label of its own. */
static struct {
    uint64_t expect, pc, regs[31], value;
    int seen, reg;
} fault;

static void on_fault(int sig, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    (void)sig;
    (void)info;
    fault.seen++;
    fault.pc = uc->uc_mcontext.pc;
    memcpy(fault.regs, (const void *)uc->uc_mcontext.regs, sizeof(fault.regs));
    if (fault.seen > 3)
        _exit(99);
    /* Repair one register and retry the instruction: a rewrite that did not
     * reach the application would fault again at the same address. */
    uc->uc_mcontext.regs[fault.reg] = fault.value;
    /* Clobber the reserved registers here; only the frame decides. */
    __asm__ volatile("mov x16, #0x661\n mov x17, #0x662\n mov x18, #0x663"
                     ::: "x16", "x17", "x18");
}

static void arm_fault(int reg, uint64_t value)
{
    memset(&fault, 0, sizeof(fault));
    fault.reg = reg;
    fault.value = value;
}

/* The handler saw the faulting instruction once, with the application's
 * reserved registers. */
static int frame(int which, uint64_t sr)
{
    static const int number[3] = {16, 17, 18};
    if (fault.seen != 1 || !fault.expect || fault.pc != fault.expect)
        return 0;
    for (int i = 0; i < 3; i++)
        if (fault.regs[number[i]] != (i == which ? sr : sentinel[i]))
            return 0;
    return 1;
}

#define BAD 0x10000ull
#define RECORD "adr x5, 1f\n str x5, [x2]\n1: "

/* One shape set per reserved register. SR and WSR name it, WHICH indexes it
 * in `out` and SRN is its number in a signal frame. */
#define SHAPE_SET(SR, WSR, WHICH, SRN)                                                        \
static void shapes_##SRN(void)                                                                \
{                                                                                             \
    const int which = WHICH;                                                                  \
    uint64_t out[3], r, tpidr;                                                                \
    const uint64_t t = (uint64_t)table, m = (uint64_t)scratch;                                \
    __asm__ volatile("mrs %0, tpidr_el0" : "=r"(tpidr));                                      \
                                                                                              \
    /* Loads based on the register. */                                                        \
    r = RUN(SR, "ldr x0, [" STR(SR) ", #8]", t, 0, 0, out);                                   \
    check("ldr x0,[" STR(SR) ",#8]", r == table[1] && reserved(out, which, t));               \
    r = RUN(SR, "ldrb w0, [" STR(SR) ", #3]", t, 0, 0, out);                                  \
    check("ldrb w0,[" STR(SR) ",#3]", r == 0x11 && reserved(out, which, t));                  \
    r = RUN(SR, "ldrsw x0, [" STR(SR) ", #56]", t, 0, 0, out);                                \
    check("ldrsw x0,[" STR(SR) ",#56]",                                                       \
          r == 0xfffffffff8888888ull && reserved(out, which, t));                             \
    r = RUN(SR, "ldp x0, x5, [" STR(SR) ", #16]\n add x0, x0, x5", t, 0, 0, out);              \
    check("ldp x0,x5,[" STR(SR) ",#16]", r == table[2] + table[3] && reserved(out, which, t)); \
    r = RUN(SR, "ldr x0, [" STR(SR) ", x1, lsl #3]", t, 4, 0, out);                            \
    check("ldr x0,[" STR(SR) ",x1,lsl #3]", r == table[4] && reserved(out, which, t));         \
    r = RUN(SR, "mov x0, #5\n ldr x0, [" STR(SR) ", x0, lsl #3]", t, 0, 0, out);               \
    check("ldr x0,[" STR(SR) ",x0,lsl #3]", r == table[5] && reserved(out, which, t));         \
    r = RUN(SR, "ldr x0, [x1, " STR(SR) ", lsl #3]", 6, t, 0, out);                            \
    check("ldr x0,[x1," STR(SR) ",lsl #3]", r == table[6] && reserved(out, which, 6));         \
    r = RUN(SR, "ldr q0, [" STR(SR) "]\n fmov x0, d0", t, 0, 0, out);                          \
    check("ldr q0,[" STR(SR) "]", r == table[0] && reserved(out, which, t));                   \
    r = RUN(SR, "ldur x0, [" STR(SR) ", #1]", t, 0, 0, out);                                   \
    check("ldur x0,[" STR(SR) ",#1]",                                                          \
          r == ((table[0] >> 8) | (table[1] << 56)) && reserved(out, which, t));               \
                                                                                              \
    /* Writeback forms and loads into the register. */                                         \
    r = RUN(SR, "ldr x0, [" STR(SR) "], #8", t, 0, 0, out);                                    \
    check("ldr x0,[" STR(SR) "],#8", r == table[0] && reserved(out, which, t + 8));            \
    r = RUN(SR, "ldr x0, [" STR(SR) ", #8]!", t, 0, 0, out);                                   \
    check("ldr x0,[" STR(SR) ",#8]!", r == table[1] && reserved(out, which, t + 8));           \
    r = RUN(SR, "ldp x0, x5, [" STR(SR) ", #16]!\n add x0, x0, x5", t, 0, 0, out);             \
    check("ldp x0,x5,[" STR(SR) ",#16]!",                                                      \
          r == table[2] + table[3] && reserved(out, which, t + 16));                           \
    r = RUN(SR, "ldr " STR(SR) ", [" STR(SR) ", #16]", t, 0, 0, out);                          \
    check("ldr " STR(SR) ",[" STR(SR) ",#16]", !r && reserved(out, which, table[2]));          \
    r = RUN(SR, "ldr " STR(SR) ", [x1, #24]", 7, t, 0, out);                                   \
    check("ldr " STR(SR) ",[x1,#24]", !r && reserved(out, which, table[3]));                   \
    r = RUN(SR, "ldr " STR(WSR) ", [x1, #24]", ~0ull, t, 0, out);                              \
    check("ldr " STR(WSR) ",[x1,#24]", !r && reserved(out, which, (uint32_t)table[3]));        \
    r = RUN(SR, "ldp x0, " STR(SR) ", [x1]", 7, t, 0, out);                                    \
    check("ldp x0," STR(SR) ",[x1]", r == table[0] && reserved(out, which, table[1]));         \
    r = RUN(SR, "ldp " STR(SR) ", x0, [x1]", 7, t, 0, out);                                    \
    check("ldp " STR(SR) ",x0,[x1]", r == table[1] && reserved(out, which, table[0]));         \
                                                                                              \
    /* Stores of the register and stores based on it. */                                       \
    memset(scratch, 0, sizeof(scratch));                                                       \
    r = RUN(SR, "str " STR(SR) ", [x1]\n stp x2, " STR(SR) ", [x1, #8]\n"                      \
                " stp " STR(SR) ", x2, [x1, #24]", 0xabcdef, m, 0x77, out);                    \
    check("str/stp of " STR(SR),                                                               \
          !r && scratch[0] == 0xabcdef && scratch[1] == 0x77 && scratch[2] == 0xabcdef &&      \
              scratch[3] == 0xabcdef && scratch[4] == 0x77 && reserved(out, which, 0xabcdef)); \
    memset(scratch, 0, sizeof(scratch));                                                       \
    r = RUN(SR, "str x1, [" STR(SR) "]\n str w2, [" STR(SR) ", #12]\n"                         \
                " stp x1, x2, [" STR(SR) ", #16]\n str x1, [" STR(SR) ", #32]!\n"              \
                " str x2, [" STR(SR) "], #8", m, 0x1234, 0x99, out);                           \
    check("stores based on " STR(SR),                                                          \
          !r && scratch[0] == 0x1234 && scratch[1] == 0x9900000000ull &&                       \
              scratch[2] == 0x1234 && scratch[3] == 0x99 && scratch[4] == 0x99 &&              \
              reserved(out, which, m + 40));                                                   \
    memset(scratch, 0, sizeof(scratch));                                                       \
    r = RUN(SR, "str " STR(SR) ", [" STR(SR) "]", m, 0, 0, out);                               \
    check("str " STR(SR) ",[" STR(SR) "]",                                                     \
          !r && scratch[0] == m && reserved(out, which, m));                                   \
                                                                                              \
    /* Moves. */                                                                               \
    r = RUN(SR, "mov x0, " STR(SR), 0x5a5a5a5a5a5a5a5aull, 0, 0, out);                         \
    check("mov x0," STR(SR),                                                                   \
          r == 0x5a5a5a5a5a5a5a5aull && reserved(out, which, 0x5a5a5a5a5a5a5a5aull));          \
    r = RUN(SR, "mov " STR(SR) ", x1", 1, 0xa5a5a5a5a5a5a5a5ull, 0, out);                      \
    check("mov " STR(SR) ",x1", !r && reserved(out, which, 0xa5a5a5a5a5a5a5a5ull));            \
    r = RUN(SR, "mov w0, " STR(WSR), 0x5a5a5a5a12345678ull, 0, 0, out);                        \
    check("mov w0," STR(WSR),                                                                  \
          r == 0x12345678 && reserved(out, which, 0x5a5a5a5a12345678ull));                     \
    r = RUN(SR, "mov " STR(WSR) ", w1", ~0ull, 0xa5a5a5a587654321ull, 0, out);                 \
    check("mov " STR(WSR) ",w1", !r && reserved(out, which, 0x87654321));                      \
    r = RUN(SR, "mov " STR(SR) ", xzr", 9, 0, 0, out);                                         \
    check("mov " STR(SR) ",xzr", !r && reserved(out, which, 0));                               \
    r = RUN(SR, "mov " STR(SR) ", " STR(SR), 0x31337, 0, 0, out);                              \
    check("mov " STR(SR) "," STR(SR), !r && reserved(out, which, 0x31337));                    \
    r = RUN(SR, "mov " STR(SR) ", sp\n mov x0, sp\n sub x0, x0, " STR(SR), 9, 0, 0, out);      \
    check("mov " STR(SR) ",sp", !r && witnesses(out, which));                                  \
                                                                                              \
    /* Arithmetic, flags and address formation. */                                              \
    r = RUN(SR, "add " STR(SR) ", " STR(SR) ", #1\n add x0, " STR(SR) ", x1\n"                 \
                " madd x0, x0, " STR(SR) ", x2", 10, 5, 3, out);                               \
    check("add/madd " STR(SR), r == 16 * 11 + 3 && reserved(out, which, 11));                   \
    r = RUN(SR, "cmp " STR(SR) ", x1\n cset w0, lo\n csel " STR(SR) ", x1, x2, lo",             \
            3, 4, 9, out);                                                                      \
    check("cmp/csel " STR(SR), r == 1 && reserved(out, which, 4));                              \
    r = RUN(SR, "adds " STR(SR) ", " STR(SR) ", x1\n cset w0, cs", ~0ull, 2, 0, out);           \
    check("adds " STR(SR), r == 1 && reserved(out, which, 1));                                  \
    r = RUN(SR, "movz " STR(SR) ", #0x1234, lsl #16\n movk " STR(SR) ", #0x5678",               \
            0, 0, 0, out);                                                                      \
    check("movz/movk " STR(SR), !r && reserved(out, which, 0x12345678));                        \
    r = RUN(SR, "adr " STR(SR) ", 1f\n adr x0, 1f\n1: sub x0, x0, " STR(SR), 5, 0, 0, out);     \
    check("adr " STR(SR), !r && witnesses(out, which) && out[which] != 5);                      \
    /* ADR into the register and a load through it: the compiler may hold the  \
     * address in the load's destination, and fold a test of a reload. */      \
    r = RUN(SR, "adr " STR(SR) ", 3f\n ldr w0, [" STR(SR) "]\n b 4f\n"                          \
                "3: .word 0x3c3c3c3c\n4:", 5, 0, 0, out);                                       \
    check("adr " STR(SR) " then a load through it",                                             \
          r == 0x3c3c3c3c && witnesses(out, which) && out[which] != 5);                         \
    r = RUN(SR, "adr " STR(SR) ", 3f\n ldr " STR(WSR) ", [" STR(SR) "]\n"                       \
                " cbz " STR(SR) ", 5f\n mov x0, #2\n b 4f\n"                                    \
                "3: .word 0\n5: mov x0, #1\n4:", 9, 0, 0, out);                                 \
    check("adr " STR(SR) ", reload and cbz", r == 1 && reserved(out, which, 0));                \
    r = RUN(SR, "mrs " STR(SR) ", tpidr_el0\n mrs x0, tpidr_el0\n sub x0, x0, " STR(SR),        \
            5, 0, 0, out);                                                                       \
    check("mrs " STR(SR) ",tpidr_el0", !r && tpidr && reserved(out, which, tpidr));              \
    r = RUN(SR, "ubfx x0, " STR(SR) ", #8, #8\n bfi " STR(SR) ", x1, #0, #4",                   \
            0xab00, 0xf, 0, out);                                                                \
    check("ubfx/bfi " STR(SR), r == 0xab && reserved(out, which, 0xab0f));                       \
                                                                                              \
    /* Branches on and through the register. */                                                  \
    r = RUN(SR, "cbz " STR(SR) ", 1f\n mov x0, #2\n b 2f\n1: mov x0, #1\n2:", 0, 0, 0, out);     \
    check("cbz " STR(SR), r == 1 && reserved(out, which, 0));                                    \
    r = RUN(SR, "cbnz " STR(WSR) ", 1f\n mov x0, #2\n b 2f\n1: mov x0, #1\n2:",                  \
            0x100000000ull, 0, 0, out);                                                           \
    check("cbnz " STR(WSR), r == 2 && reserved(out, which, 0x100000000ull));                      \
    r = RUN(SR, "tbnz " STR(SR) ", #40, 1f\n mov x0, #2\n b 2f\n1: mov x0, #1\n2:",               \
            1ull << 40, 0, 0, out);                                                                \
    check("tbnz " STR(SR), r == 1 && reserved(out, which, 1ull << 40));                            \
    r = RUN(SR, "tbz " STR(WSR) ", #5, 1f\n mov x0, #2\n b 2f\n1: mov x0, #1\n2:",                \
            0, 0, 0, out);                                                                         \
    check("tbz " STR(WSR), r == 1 && reserved(out, which, 0));                                     \
    r = RUN(SR, "adr " STR(SR) ", 1f\n br " STR(SR) "\n mov x0, #2\n1: add x0, x0, #1",           \
            0, 0, 0, out);                                                                         \
    check("br " STR(SR), r == 1 && witnesses(out, which));                                         \
    r = RUN(SR, "mov x9, x30\n adr " STR(SR) ", 1f\n blr " STR(SR) "\n b 2f\n"                    \
                "1: mov x0, #7\n ret\n2: mov x30, x9", 0, 0, 0, out);                             \
    check("blr " STR(SR), r == 7 && witnesses(out, which));                                        \
    r = RUN(SR, "mov x9, x30\n bl 1f\n b 2f\n1: add x0, " STR(SR) ", #1\n"                        \
                " add " STR(SR) ", " STR(SR) ", #2\n ret\n2: mov x30, x9", 0x4b0, 0, 0, out);     \
    check("bl with " STR(SR) " live", r == 0x4b1 && reserved(out, which, 0x4b2));                 \
                                                                                              \
    /* Cache maintenance through the register ends the logical block. */                           \
    r = RUN(SR, "dc cvau, " STR(SR) "\n dsb ish\n ic ivau, " STR(SR) "\n dsb ish\n isb\n"         \
                " ldr w0, [" STR(SR) "]", (const void *)shapes_##SRN, 0, 0, out);                 \
    check("dc cvau/ic ivau " STR(SR),                                                              \
          r == *(const uint32_t *)(const void *)shapes_##SRN &&                                    \
              reserved(out, which, (uint64_t)(const void *)shapes_##SRN));                         \
                                                                                              \
    /* Exclusives and atomics naming the register. */                                              \
    memset(scratch, 0, sizeof(scratch));                                                           \
    scratch[0] = 40;                                                                               \
    scratch[1] = 0x5151;                                                                           \
    r = RUN(SR, "1: ldxr x0, [" STR(SR) "]\n add x5, x0, #1\n stxr w6, x5, [" STR(SR) "]\n"       \
                " cbnz w6, 1b", m, 0, 0, out);                                                     \
    check("ldxr/stxr [" STR(SR) "]", r == 40 && scratch[0] == 41 && reserved(out, which, m));      \
    r = RUN(SR, "1: ldxr " STR(SR) ", [x1]\n add x5, " STR(SR) ", #1\n stxr w6, x5, [x1]\n"       \
                " cbnz w6, 1b", 0, m, 0, out);                                                      \
    check("ldxr " STR(SR) ",[x1]", !r && scratch[0] == 42 && reserved(out, which, 41));            \
    r = RUN(SR, "1: ldxr x5, [x1]\n add x5, x5, #1\n stxr " STR(WSR) ", x5, [x1]\n"               \
                " cbnz " STR(WSR) ", 1b", ~0ull, m, 0, out);                                       \
    check("stxr " STR(WSR) " status", !r && scratch[0] == 43 && reserved(out, which, 0));          \
    r = RUN(SR, "1: ldxp x0, " STR(SR) ", [x1]\n add x0, x0, #1\n"                                 \
                " stxp w6, x0, " STR(SR) ", [x1]\n cbnz w6, 1b", 0, m, 0, out);                    \
    check("ldxp x0," STR(SR) ",[x1]",                                                               \
          r == 44 && scratch[0] == 44 && scratch[1] == 0x5151 &&                                    \
              reserved(out, which, 0x5151));                                                         \
    scratch[0] = 50;                                                                                 \
    r = RUN(SR, ".arch_extension lse\n ldadd x1, x0, [" STR(SR) "]", m, 2, 0, out);                  \
    check("ldadd [" STR(SR) "]", r == 50 && scratch[0] == 52 && reserved(out, which, m));            \
    r = RUN(SR, ".arch_extension lse\n mov x0, x2\n cas x0, x1, [" STR(SR) "]", m, 60, 52, out);     \
    check("cas [" STR(SR) "]", r == 52 && scratch[0] == 60 && reserved(out, which, m));              \
    scratch[0] = 70;                                                                                 \
    r = RUN(SR, ".arch_extension lse\n ldadd x2, " STR(SR) ", [x1]", 0, m, 3, out);                  \
    check("ldadd into " STR(SR), !r && scratch[0] == 73 && reserved(out, which, 70));                \
                                                                                              \
    /* Faults: the handler sees the application's registers at the faulting    \
     * instruction, and the register it rewrites is the one retried with. */   \
    memset(scratch, 0, sizeof(scratch));                                                              \
    arm_fault(SRN, t);                                                                                \
    r = RUN(SR, RECORD "ldr x0, [" STR(SR) ", #8]", BAD, 0, &fault.expect, out);                      \
    check("fault in ldr x0,[" STR(SR) ",#8]: frame", frame(which, BAD));                              \
    check("fault in ldr x0,[" STR(SR) ",#8]: resume",                                                 \
          r == table[1] && reserved(out, which, t));                                                  \
    arm_fault(SRN, t);                                                                                \
    r = RUN(SR, RECORD "ldp x0, x5, [" STR(SR) ", #16]\n add x0, x0, x5", BAD, 0,                     \
            &fault.expect, out);                                                                      \
    check("fault in ldp x0,x5,[" STR(SR) ",#16]: frame", frame(which, BAD));                          \
    check("fault in ldp x0,x5,[" STR(SR) ",#16]: resume",                                             \
          r == table[2] + table[3] && reserved(out, which, t));                                       \
    arm_fault(1, m);                                                                                  \
    r = RUN(SR, RECORD "str " STR(SR) ", [x1, #8]", 0xfeed, BAD, &fault.expect, out);                 \
    check("fault in str " STR(SR) ",[x1,#8]: frame", frame(which, 0xfeed));                           \
    check("fault in str " STR(SR) ",[x1,#8]: resume",                                                 \
          !r && scratch[1] == 0xfeed && reserved(out, which, 0xfeed));                                \
    arm_fault(1, t);                                                                                  \
    r = RUN(SR, RECORD "ldr " STR(SR) ", [x1, #8]", 0xfeed, BAD, &fault.expect, out);                 \
    check("fault in ldr " STR(SR) ",[x1,#8]: frame", frame(which, 0xfeed));                           \
    check("fault in ldr " STR(SR) ",[x1,#8]: resume", !r && reserved(out, which, table[1]));          \
    arm_fault(SRN, t);                                                                                \
    r = RUN(SR, RECORD "ldr x0, [" STR(SR) "], #8", BAD, 0, &fault.expect, out);                      \
    check("fault in ldr x0,[" STR(SR) "],#8: frame", frame(which, BAD));                              \
    check("fault in ldr x0,[" STR(SR) "],#8: resume",                                                 \
          r == table[0] && reserved(out, which, t + 8));                                              \
                                                                                              \
    /* The register stays live across many blocks. */                                                 \
    r = RUN(SR, "1: add " STR(SR) ", " STR(SR) ", #3\n ldr x5, [x2, #8]\n add x0, x0, x5\n"           \
                " sub x1, x1, #1\n cbnz x1, 1b", 7, 20000, table, out);                               \
    check("live across 20000 blocks",                                                                  \
          r == 20000 * table[1] && reserved(out, which, 7 + 60000));                                   \
    r = RUN(SR, "1: ldr x5, [" STR(SR) ", #8]\n add x0, x0, x5\n sub x1, x1, #1\n cbnz x1, 1b",       \
            t, 20000, 0, out);                                                                         \
    check("20000 loads based on " STR(SR),                                                             \
          r == 20000 * table[1] && reserved(out, which, t));                                           \
                                                                                              \
    /* A raw clone, so the register is the application's across the syscall.    \
     * x4 already holds the zero the unused TLS argument needs. */              \
    r = RUN(SR, "mov x8, #220\n mov x0, #17\n mov x1, #0\n mov x2, #0\n mov x3, #0\n"                  \
                " svc #0\n cbnz x0, 1f\n"                                                              \
                " mov x9, #0x4321\n cmp " STR(SR) ", x9\n cset w0, ne\n"                              \
                " mov x8, #94\n svc #0\n1:", 0x4321, 0, 0, out);                                       \
    int status = -1;                                                                                    \
    require((pid_t)r > 0 && waitpid((pid_t)r, &status, 0) == (pid_t)r);                                \
    check("clone: the child sees " STR(SR), WIFEXITED(status) && !WEXITSTATUS(status));                \
    check("clone: the parent keeps " STR(SR), reserved(out, which, 0x4321));                           \
}

SHAPE_SET(x16, w16, 0, 16)
SHAPE_SET(x17, w17, 1, 17)
SHAPE_SET(x18, w18, 2, 18)

/* All three live at once in a thread of the same address space, which enters
 * the shared cache warm and keeps its own credit. */
static void *shape_thread(void *argument)
{
    uint64_t id = (uint64_t)(uintptr_t)argument, slot = 0, ok = 1;
    for (int round = 0; round < 4 && ok; round++) {
        register uint64_t x0 __asm__("x0") = 0;
        register uint64_t x1 __asm__("x1") = id;
        register uint64_t x2 __asm__("x2") = (uint64_t)&slot;
        register uint64_t x3 __asm__("x3") = (uint64_t)table;
        register uint64_t a16 __asm__("x4") = 0;
        register uint64_t a17 __asm__("x11") = 0;
        register uint64_t a18 __asm__("x12") = 0;
        __asm__ volatile("mov x16, x1\n add x17, x1, #100\n add x18, x1, #200\n"
                         " mov x10, #2000\n"
                         "1: ldr x5, [x3, x16, lsl #3]\n add x0, x0, x5\n"
                         " add x16, x16, #1\n ldr x6, [x3, x16, lsl #3]\n"
                         " sub x16, x16, #1\n add x0, x0, x6\n"
                         " str x17, [x2]\n ldr x7, [x2]\n subs x9, x7, x17\n b.ne 2f\n"
                         " str x18, [x2]\n ldr x7, [x2]\n subs x9, x7, x18\n b.ne 2f\n"
                         " subs x10, x10, #1\n b.ne 1b\n b 3f\n"
                         "2: mov x0, #0\n"
                         "3: mov x4, x16\n mov x11, x17\n mov x12, x18\n"
                         : "+r"(x0), "+r"(x1), "+r"(x2), "+r"(x3), "+r"(a16), "+r"(a17),
                           "+r"(a18)
                         :
                         : "x5", "x6", "x7", "x9", "x10", "x16", "x17", "x18", "cc",
                           "memory");
        ok = x0 == 2000 * (table[id] + table[id + 1]) && a16 == id && a17 == id + 100 &&
            a18 == id + 200;
    }
    return (void *)(uintptr_t)ok;
}

static const uint64_t storm_base = 0x5170000000000000ull;

static void on_storm(int sig, siginfo_t *info, void *context)
{
    const uint64_t *regs = (const uint64_t *)((ucontext_t *)context)->uc_mcontext.regs;
    (void)sig;
    (void)info;
    /* Each register advances by its own stride from its own base, so a
     * borrowed, spilled or stale value is one that is not a multiple of it. */
    if (regs[16] < storm_base || (regs[16] - storm_base) % 3 != 0 ||
        regs[17] < storm_base + 1 || (regs[17] - storm_base - 1) % 5 != 0 ||
        regs[18] < storm_base + 2 || (regs[18] - storm_base - 2) % 7 != 0)
        storm_bad++;
    __asm__ volatile("mov x16, #0x661\n mov x17, #0x662\n mov x18, #0x663"
                     ::: "x16", "x17", "x18");
    storm_acknowledge();
}

static int storm(void)
{
    pthread_t sender = storm_start(on_storm);
    register uint64_t x0 __asm__("x0") = (uint64_t)&storm_ready;
    register uint64_t x1 __asm__("x1") = FUTEX_WAKE_PRIVATE;
    register uint64_t x2 __asm__("x2") = 1;
    register uint64_t x8 __asm__("x8") = SYS_futex;
    register uint64_t a16 __asm__("x4") = 0;
    register uint64_t a17 __asm__("x11") = 0;
    register uint64_t a18 __asm__("x12") = 0;
    /* The reserved registers are the loop's own from before the sender is
     * released, so no frame can legitimately show another thread's value.
     * The loop yields once per 64 iterations: on one CPU the sender needs a
     * turn, and nothing is allowed to depend on how long a turn takes. */
    __asm__ volatile("mov x16, %[base]\n add x17, x16, #1\n add x18, x16, #2\n"
                     " mov w9, #1\n str w9, [x0]\n svc #0\n"
                     "1: mov x13, #64\n"
                     "2: add x16, x16, #3\n add x17, x17, #5\n add x18, x18, #7\n"
                     " subs x13, x13, #1\n b.ne 2b\n"
                     " mov x8, #124\n svc #0\n"
                     " ldr w9, [%[done]]\n cbz w9, 1b\n"
                     " mov x4, x16\n mov x11, x17\n mov x12, x18\n"
                     : "+r"(x0), "+r"(x8), "+r"(a16), "+r"(a17), "+r"(a18)
                     : [base] "r"(storm_base), [done] "r"(&storm_done), "r"(x1), "r"(x2)
                     : "x9", "x13", "x16", "x17", "x18", "cc", "memory");
    /* Copy the results out before any call: a register variable holds its
     * value only up to the next one. */
    const uint64_t final16 = a16, final17 = a17, final18 = a18;
    require(!pthread_join(sender, NULL));
    int ok = storm_acked == STORM_SIGNALS && storm_bad == 0 && final16 > storm_base &&
        (final16 - storm_base) % 3 == 0 && (final17 - storm_base - 1) % 5 == 0 &&
        (final18 - storm_base - 2) % 7 == 0;
    if (!ok)
        fprintf(stderr, "storm acked=%u bad=%llu x16=%llx x17=%llx x18=%llx\n", storm_acked,
                (unsigned long long)storm_bad, (unsigned long long)final16,
                (unsigned long long)final17, (unsigned long long)final18);
    return ok;
}

static void architecture(void)
{
    struct sigaction action, previous = {.sa_handler = SIG_DFL};
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_fault;
    action.sa_flags = SA_SIGINFO;
    require(!sigaction(SIGSEGV, &action, NULL) && !sigaction(SIGBUS, &action, NULL));
    /* The LSE shapes below are unconditional, so the shape count is the same
     * on every host; a processor without them is a prerequisite failure. */
    require(getauxval(AT_HWCAP) & HWCAP_ATOMICS);
    shapes_16();
    shapes_17();
    shapes_18();
    require(!sigaction(SIGSEGV, &previous, NULL) && !sigaction(SIGBUS, &previous, NULL));

    pthread_t threads[4];
    int all = 1;
    for (uintptr_t i = 0; i < 4; i++)
        require(!pthread_create(&threads[i], NULL, shape_thread, (void *)i));
    for (int i = 0; i < 4; i++) {
        void *result;
        require(!pthread_join(threads[i], &result));
        all &= result != NULL;
    }
    check("threads keep their own reserved registers", all);
    check("signals while a loop holds all three live", storm());
}

#else /* AMD64 */

/* The translator keeps its temporaries, branch target and credit in a shared
 * writable page, so the contract here is that it reads and writes neither the
 * application's registers nor the red zone it owns below RSP, and that a
 * rewritten RIP-relative access still names the application's address.
 *
 * Each register's sentinel names the register, as a C constant and as the
 * same assembler literal. */
#define REGS(X) \
    X(rax, 01) X(rbx, 02) X(rcx, 03) X(rdx, 04) X(rsi, 05) X(rdi, 06) X(rbp, 07) \
    X(r8, 08) X(r9, 09) X(r10, 0a) X(r11, 0b) X(r12, 0c) X(r13, 0d) X(r14, 0e) X(r15, 0f)
#define SENT_V(id) 0x##id##a5a55a5a0000##id
#define SENT_T(id) "0x" #id "a5a55a5a0000" #id
#define LOAD_ONE(reg, id) "movabs $" SENT_T(id) ",%" #reg "\n"
#define LOAD_SENTINELS REGS(LOAD_ONE)
#define STORE_ONE(reg, id) "mov %" #reg ",out_" #reg "(%rip)\n"
#define STORE_SENTINELS REGS(STORE_ONE)
#define DECLARE_ONE(reg, id) uint64_t out_##reg;
#define SAVE "push %rbx\n push %rbp\n push %r12\n push %r13\n push %r14\n push %r15\n"
#define RESTORE "pop %r15\n pop %r14\n pop %r13\n pop %r12\n pop %rbp\n pop %rbx\n"

/* The red zone, in bytes and in words, as both C and assembler constants.
 * A fill or compare indexes it as -(RED_ZONE + 8)(%rsp,%rcx,8) for a count
 * running down from RED_WORDS to one. */
#define RED_ZONE 128
#define RED_WORDS 16
REGS(DECLARE_ONE)
uint64_t landed;
uint64_t datum = 0x0d0d0d0d0d0d0d0dull;
uint64_t ticks;
uint64_t identity;
uint64_t transfer_rsp;
uint64_t guarded[512] __attribute__((aligned(4096)));
volatile int storm_live;
uint64_t storm_pattern[RED_WORDS];

static int sentinels_kept(void)
{
    int ok = 1;
#define CHECK_ONE(reg, id) ok &= out_##reg == SENT_V(id);
    REGS(CHECK_ONE)
#undef CHECK_ONE
    return ok;
}

extern uint64_t sweep(void);
extern uint64_t sweep_syscall(void);
extern uint64_t red_zone(const uint64_t *);
extern uint64_t indirect_sweep(void);
extern uint64_t rip_relative(uint64_t *);
extern uint64_t fault_access(uint64_t);
extern uint64_t rip_fault(void);
extern uint64_t storm_loop(void);
extern uint64_t mem_call(uint64_t);
extern uint64_t mem_jump(uint64_t);
extern uint64_t rip_call(uint64_t);
extern char fault_access_pc[], rip_fault_pc[], mem_call_pc[], mem_jump_pc[], rip_call_pc[];
extern char pure_leaf[];
extern void iretq_round(void);
extern char iretq_pc[], iretq_landed[];

/* IRETQ's five stack words, and what iretq_round loads and observes. */
struct iretq_frame {
    uint64_t rip, cs, flags, rsp, ss;
} *iretq_frame;
uint64_t iretq_home, iretq_before, iretq_after, iretq_rsp;

__asm__(".text\n"
        ".globl sweep, sweep_syscall, red_zone, indirect_sweep, rip_relative\n"
        ".globl fault_access, fault_access_pc, rip_fault, rip_fault_pc, storm_loop\n"

        /* Sentinels in every general register across a direct call and
         * return, an indirect call through RAX, a taken and an untaken
         * conditional branch, a direct jump and an indirect jump through R11.
         * RAX and R11 carry their sentinels only up to their own transfer and
         * are reloaded after it; every other register must come back
         * untouched. Storing the results is itself a RIP-relative access. */
        "sweep:\n" SAVE
        " mov %rsp,%r9\n push %r9\n"
        LOAD_SENTINELS
        " call pure_leaf\n"
        " jmp 1f\n"
        "1: cmp %rbx,%rbx\n je 2f\n ud2\n"
        "2: jne 3f\n"
        "3: lea 4f(%rip),%rax\n call *%rax\n"
        LOAD_ONE(rax, 01)
        " lea 5f(%rip),%r11\n jmp *%r11\n ud2\n"
        "5:" LOAD_ONE(r11, 0b)
        STORE_SENTINELS
        " pop %r9\n xor %eax,%eax\n cmp %rsp,%r9\n sete %al\n"
        RESTORE " ret\n"
        "4: ret\n"
        "pure_leaf: ret\n"

        /* RCX and R11 belong to the kernel across SYSCALL and RAX takes the
         * result, so the other twelve must survive it unchanged. The result
         * goes to memory rather than to a register under test. */
        "sweep_syscall:\n" SAVE
        LOAD_SENTINELS
        " mov $39,%eax\n syscall\n"
        " mov %rax,identity(%rip)\n"
        LOAD_ONE(rax, 01) LOAD_ONE(rcx, 03) LOAD_ONE(r11, 0b)
        STORE_SENTINELS
        " mov identity(%rip),%rax\n"
        RESTORE " ret\n"

        /* The red zone below RSP survives a syscall, a rewritten
         * RIP-relative access and an indirect jump. RDI holds the pattern;
         * the routine makes no call, which would overwrite the red zone
         * itself. */
        "red_zone:\n"
        " mov $" STR(RED_WORDS) ",%ecx\n"
        "1: mov -8(%rdi,%rcx,8),%rax\n mov %rax,-136(%rsp,%rcx,8)\n"
        " dec %rcx\n jnz 1b\n"
        " mov $39,%eax\n syscall\n"
        " mov ticks(%rip),%rdx\n addq $1,ticks(%rip)\n"
        " lea 2f(%rip),%rax\n jmp *%rax\n ud2\n"
        "2: mov $" STR(RED_WORDS) ",%ecx\n xor %eax,%eax\n"
        "3: mov -136(%rsp,%rcx,8),%rdx\n cmp -8(%rdi,%rcx,8),%rdx\n jne 4f\n"
        " dec %rcx\n jnz 3b\n inc %eax\n"
        "4: ret\n"

        /* An indirect jump and an indirect call through each register in
         * turn, each landing pad setting its own bit. */
#define THROUGH(reg, id) \
    " lea 1f(%rip),%" #reg "\n jmp *%" #reg "\n ud2\n" \
    "1: orq $(1<<(0x" #id "-1)),landed(%rip)\n" \
    " lea 2f(%rip),%" #reg "\n call *%" #reg "\n jmp 3f\n" \
    "2: orq $(1<<(0x" #id "+15)),landed(%rip)\n ret\n" \
    "3:\n"
        "indirect_sweep:\n" SAVE
        REGS(THROUGH)
        " mov landed(%rip),%rax\n"
        RESTORE " ret\n"

        /* Every RIP-relative form the translator rewrites must still name the
         * application's datum: RDI receives four observations of it. */
        "rip_relative:\n"
        " lea datum(%rip),%rax\n mov %rax,(%rdi)\n"
        " mov datum(%rip),%rax\n mov %rax,8(%rdi)\n"
        " movq $0x1234,datum(%rip)\n addq $1,datum(%rip)\n"
        " cmpq $0x1235,datum(%rip)\n jne 1f\n"
        " mov datum(%rip),%rax\n mov %rax,16(%rdi)\n"
        " lea datum(%rip),%rax\n mov (%rax),%rcx\n mov %rcx,24(%rdi)\n"
        " mov $1,%eax\n ret\n"
        "1: xor %eax,%eax\n ret\n"

        /* A fault on an ordinary base register and on a RIP-relative access.
         * The handler repairs the frame and the instruction is retried. */
        "fault_access:\n"
        "fault_access_pc: mov (%rdi),%rax\n ret\n"
        "rip_fault:\n"
        "rip_fault_pc: mov guarded(%rip),%rax\n ret\n"

        /* Transfers whose target is in memory that faults. The translator
         * reads the target through RAX before it pushes a return address, so
         * the frame shows whether it had put both back. */
#define TRANSFER(name, instruction) \
    #name ":\n" LOAD_ONE(rax, 01) " mov %rsp,transfer_rsp(%rip)\n" \
    #name "_pc: " instruction "\n ret\n"
        TRANSFER(mem_call, "call *(%rdi)")
        TRANSFER(mem_jump, "jmp *(%rdi)")
        TRANSFER(rip_call, "call *guarded(%rip)")

        /* IRETQ from the stack at iretq_frame, with the flags iretq_before
         * and a sentinel in every register. Neither MOV nor the RIP-relative
         * stores change the flags it loaded. */
        "iretq_round:\n" SAVE
        " mov %rsp,iretq_home(%rip)\n"
        " pushq iretq_before(%rip)\n popfq\n"
        LOAD_SENTINELS
        " mov iretq_frame(%rip),%rsp\n"
        "iretq_pc: iretq\n ud2\n"
        "iretq_landed: mov %rsp,iretq_rsp(%rip)\n"
        STORE_SENTINELS
        " mov iretq_home(%rip),%rsp\n"
        " pushfq\n popq iretq_after(%rip)\n"
        " pushq $0x202\n popfq\n"
        RESTORE " ret\n"

        /* A loop holding sentinels in the callee-saved registers and its own
         * pattern in the red zone, interrupted by one signal at a time. It
         * makes no call, so only the kernel's signal frame could reach the
         * red zone, and it yields so the sender gets its turn. Each round
         * also returns to itself with an IRETQ whose five words lie just
         * above the red zone and restore the RSP that points at them. It
         * releases the sender itself, so every signal lands on a loop that
         * already holds its values. */
        "storm_loop:\n" SAVE
        " lea -40(%rsp),%rcx\n mov %ss,%eax\n push %rax\n push %rcx\n"
        " push $0x202\n mov %cs,%eax\n push %rax\n lea 5f(%rip),%rax\n push %rax\n"
        " lea storm_pattern(%rip),%rdi\n"
        " mov $" STR(RED_WORDS) ",%ecx\n"
        "1: mov -8(%rdi,%rcx,8),%rax\n mov %rax,-136(%rsp,%rcx,8)\n"
        " dec %rcx\n jnz 1b\n"
        LOAD_ONE(r12, 0c) LOAD_ONE(r13, 0d) LOAD_ONE(r14, 0e) LOAD_ONE(r15, 0f)
        " movl $1,storm_live(%rip)\n"
        " lea storm_ready(%rip),%rdi\n movl $1,(%rdi)\n"
        " mov $" STR(FUTEX_WAKE_PRIVATE) ",%esi\n mov $1,%edx\n xor %r10d,%r10d\n"
        " mov $202,%eax\n syscall\n"
        "2: mov $24,%eax\n syscall\n"
        " iretq\n ud2\n"
        "5: mov storm_done(%rip),%eax\n test %eax,%eax\n jz 2b\n"
        " movl $0,storm_live(%rip)\n xor %eax,%eax\n"
        " movabs $" SENT_T(0c) ",%rdx\n cmp %rdx,%r12\n jne 4f\n"
        " movabs $" SENT_T(0d) ",%rdx\n cmp %rdx,%r13\n jne 4f\n"
        " movabs $" SENT_T(0e) ",%rdx\n cmp %rdx,%r14\n jne 4f\n"
        " movabs $" SENT_T(0f) ",%rdx\n cmp %rdx,%r15\n jne 4f\n"
        " lea storm_pattern(%rip),%rdi\n mov $" STR(RED_WORDS) ",%ecx\n"
        "3: mov -136(%rsp,%rcx,8),%rdx\n cmp -8(%rdi,%rcx,8),%rdx\n jne 4f\n"
        " dec %rcx\n jnz 3b\n inc %eax\n"
        "4: add $40,%rsp\n" RESTORE " ret\n");

enum { F_RAX = 0, F_RDI = 5, F_R12 = 11 };
static const int frame_register[] = {REG_RAX, REG_RBX, REG_RCX, REG_RDX, REG_RSI,
                                     REG_RDI, REG_RBP, REG_R8,  REG_R9,  REG_R10,
                                     REG_R11, REG_R12, REG_R13, REG_R14, REG_R15};
#define REGISTER_COUNT ((int)(sizeof(frame_register) / sizeof(frame_register[0])))
static const uint64_t frame_sentinel[] = {
#define SENTINEL_ONE(reg, id) SENT_V(id),
    REGS(SENTINEL_ONE)
#undef SENTINEL_ONE
};

static struct {
    uint64_t rip, rsp, address, registers[REGISTER_COUNT];
    int seen;
    void *repair;
} fault;

static void on_fault(int sig, siginfo_t *info, void *context)
{
    greg_t *g = ((ucontext_t *)context)->uc_mcontext.gregs;
    (void)sig;
    fault.seen++;
    fault.rip = (uint64_t)g[REG_RIP];
    fault.rsp = (uint64_t)g[REG_RSP];
    fault.address = (uint64_t)(uintptr_t)info->si_addr;
    for (int i = 0; i < REGISTER_COUNT; i++)
        fault.registers[i] = (uint64_t)g[frame_register[i]];
    if (fault.seen > 3)
        _exit(99);
    if (fault.repair)
        g[REG_RDI] = (greg_t)(uintptr_t)fault.repair;
    else if (mprotect(guarded, 4096, PROT_READ | PROT_WRITE))
        _exit(98);
}

static void on_storm(int sig, siginfo_t *info, void *context)
{
    const greg_t *g = ((const ucontext_t *)context)->uc_mcontext.gregs;
    (void)sig;
    (void)info;
    if (storm_live) {
        for (int i = F_R12; i < REGISTER_COUNT; i++)
            if ((uint64_t)g[frame_register[i]] != frame_sentinel[i])
                storm_bad++;
        const uint64_t *red = (const uint64_t *)(uintptr_t)(g[REG_RSP] - RED_ZONE);
        for (int i = 0; i < RED_WORDS; i++)
            if (red[i] != storm_pattern[i])
                storm_bad++;
    }
    storm_acknowledge();
}

/* `transfer` faults reading its target at `address`, is retried once the
 * handler has repaired that, and returns through a function that touches no
 * register. */
static void faulting_transfer(const char *what, uint64_t (*transfer)(uint64_t), const char *pc,
                              uint64_t address, void *repair)
{
    memset(&fault, 0, sizeof(fault));
    fault.repair = repair;
    uint64_t kept = transfer(address);
    check(what, fault.seen == 1 && fault.rip == (uint64_t)pc && fault.address == address &&
                    fault.registers[F_RAX] == SENT_V(01) &&
                    fault.registers[F_RDI] == address && fault.rsp == transfer_rsp &&
                    kept == SENT_V(01));
}

#define FLAG_NT 0x4000ull
/* CF, PF, AF, ZF, SF, DF, OF, AC and ID, which IRETQ loads and PUSHFQ shows. */
#define FLAGS_LOADED 0x240cd5ull
#define FLAGS_CLEAR 0x202ull /* IF, and the bit that is always set */
#define IRETQ_POPPED_RSP(page) ((uint64_t)(uintptr_t)(page) + 0x208)

static struct {
    uint64_t trap, error, flags;
    unsigned char *guard; /* page to make readable, or repair the frame */
    struct iretq_frame good;
} refused;

/* An IRETQ that could not complete. Repair what stopped it and retry. */
static void on_iretq(int sig, siginfo_t *info, void *context)
{
    /* Linux leaves AC as the interrupted code had it, and with AC set AMD
     * processors fault on unaligned accesses the compiler makes here. */
    __asm__ volatile("pushfq\n andq $~0x40000,(%%rsp)\n popfq" : : : "cc", "memory");
    greg_t *g = ((ucontext_t *)context)->uc_mcontext.gregs;
    refused.trap = (uint64_t)g[REG_TRAPNO];
    refused.error = (uint64_t)g[REG_ERR];
    refused.flags = (uint64_t)g[REG_EFL];
    if (fault.seen)
        _exit(97);
    fault.repair = &datum;
    on_fault(sig, info, context);
    g[REG_RDI] = (greg_t)fault.registers[F_RDI];
    if (refused.guard) {
        if (mprotect(refused.guard, 4096, PROT_READ | PROT_WRITE))
            _exit(96);
    } else {
        *iretq_frame = refused.good;
        /* Linux keeps the handler's own NT across sigreturn. */
        __asm__ volatile("pushfq\n andq $~0x4000,(%%rsp)\n popfq" : : : "cc", "memory");
    }
}

/* One iretq_round from `frame`, whose red zone must survive. */
static int iretq_from(struct iretq_frame *frame, uint64_t before, uint64_t after)
{
    uint64_t *red = (uint64_t *)frame - RED_WORDS, want = frame->rsp;
    for (int i = 0; i < RED_WORDS; i++)
        red[i] = 0x3a3a000000000000ull + (uint64_t)i;
    memset(&fault, 0, sizeof(fault));
    iretq_frame = frame;
    iretq_before = before;
    if (refused.guard)
        require(!mprotect(refused.guard, 4096, PROT_NONE));
    iretq_round();
    int ok = iretq_rsp == want && iretq_after == after && sentinels_kept();
    for (int i = 0; i < RED_WORDS; i++)
        ok &= red[i] == 0x3a3a000000000000ull + (uint64_t)i;
    return ok;
}

/* The frame of an IRETQ that did not complete shows nothing popped. */
static int iretq_unchanged(const struct iretq_frame *frame, uint64_t before)
{
    int ok = fault.seen == 1 && fault.rip == (uint64_t)iretq_pc &&
        fault.rsp == (uint64_t)frame &&
        ((refused.flags ^ before) & (FLAGS_LOADED | FLAG_NT)) == 0;
    for (int i = 0; i < REGISTER_COUNT; i++)
        ok &= fault.registers[i] == frame_sentinel[i];
    return ok;
}

static void interrupt_returns(void)
{
    static unsigned char alternate[65536] __attribute__((aligned(16)));
    stack_t stack = {.ss_sp = alternate, .ss_size = sizeof(alternate)}, old;
    struct sigaction action, segv, bus;
    uint16_t cs, ss;
    unsigned char *page = mmap(NULL, 2 * 4096, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(page != MAP_FAILED && !sigaltstack(&stack, &old));
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_iretq;
    action.sa_flags = SA_SIGINFO | SA_ONSTACK;
    require(!sigaction(SIGSEGV, &action, &segv) && !sigaction(SIGBUS, &action, &bus));
    __asm__("mov %%cs,%0\n mov %%ss,%1" : "=rm"(cs), "=rm"(ss));

    /* Unprivileged code cannot change IF or IOPL, so clearing one and
     * setting the other must have no effect. The upper bits of a selector's
     * stack word do not count. */
    struct iretq_frame *frame = (struct iretq_frame *)(page + 0x400);
    struct iretq_frame good = {.rip = (uint64_t)iretq_landed, .cs = cs, .ss = ss,
                               .flags = FLAGS_CLEAR, .rsp = IRETQ_POPPED_RSP(page)};
    *frame = good;
    frame->flags = FLAGS_LOADED | FLAG_NT | 0x3000;
    frame->cs |= 0xa5a5a5a5a5a50000;
    frame->ss |= 0x5a5a5a5a5a5a0000;
    check("IRETQ sets the flags and replaces RSP",
          iretq_from(frame, FLAGS_CLEAR, FLAGS_LOADED | FLAG_NT | FLAGS_CLEAR) && !fault.seen);
    *frame = good;
    check("IRETQ clears the flags and replaces RSP",
          iretq_from(frame, FLAGS_LOADED | FLAGS_CLEAR, FLAGS_CLEAR) && !fault.seen);

    int ok = 1;
    refused.guard = page + 4096;
    for (int readable = 0; readable < 5; readable++) {
        frame = (struct iretq_frame *)(refused.guard - 8 * readable);
        *frame = good;
        int landed = iretq_from(frame, FLAGS_LOADED | FLAGS_CLEAR, FLAGS_CLEAR);
        int unchanged = iretq_unchanged(frame, FLAGS_LOADED);
        /* Processors read the flags before the lower words, so the address
         * may be that of any unreadable one. */
        int whole = landed && unchanged && refused.trap == 14 &&
            fault.address >= (uint64_t)refused.guard && fault.address < (uint64_t)(frame + 1);
        if (!whole)
            fprintf(stderr, "IRETQ readable %d: landed %d unchanged %d trap %d address %+lld\n",
                    readable, landed, unchanged, (int)refused.trap,
                    (long long)(fault.address - (uint64_t)frame));
        ok &= whole;
    }
    check("IRETQ faults on each unreadable stack word with nothing popped", ok);

    /* A selector the processor refuses, and NT, which it refuses in long
     * mode. Each raises #GP naming the selector, or zero. */
    static const struct {
        uint16_t cs, ss, error;
        uint64_t before;
    } cases[] = {
        {0x03, 0, 0x00, FLAGS_CLEAR},   /* null */
        {0x2b, 0, 0x28, FLAGS_CLEAR},   /* the stack segment, not code */
        {0x30, 0, 0x30, FLAGS_CLEAR},   /* a more privileged RPL */
        {0, 0x03, 0x00, FLAGS_CLEAR},   /* null */
        {0, 0x33, 0x30, FLAGS_CLEAR},   /* the code segment, not writable */
        {0, 0x28, 0x28, FLAGS_CLEAR},   /* an RPL other than CPL */
        {0, 0, 0x00, FLAGS_CLEAR | FLAG_NT},
    };
    ok = cs == 0x33 && ss == 0x2b;
    refused.guard = NULL;
    refused.good = good;
    frame = (struct iretq_frame *)(page + 0x400);
    for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        *frame = good;
        if (cases[i].cs)
            frame->cs = cases[i].cs;
        if (cases[i].ss)
            frame->ss = cases[i].ss;
        int landed_whole = iretq_from(frame, cases[i].before, FLAGS_CLEAR);
        int whole = landed_whole && iretq_unchanged(frame, cases[i].before) &&
            refused.trap == 13 && refused.error == cases[i].error && !fault.address;
        if (!whole)
            fprintf(stderr, "IRETQ case %u: trap %d error %#x\n", i, (int)refused.trap,
                    (unsigned)refused.error);
        ok &= whole;
    }
    check("IRETQ raises #GP where the processor refuses it", ok);
    require(!sigaction(SIGSEGV, &segv, NULL) && !sigaction(SIGBUS, &bus, NULL));
    require(!sigaltstack(&old, NULL) && !munmap(page, 2 * 4096));
}

static void *shape_thread(void *argument)
{
    uint64_t pattern[RED_WORDS], ok = 1;
    for (int i = 0; i < RED_WORDS; i++)
        pattern[i] = 0x7e7e000000000000ull + ((uint64_t)(uintptr_t)argument << 32) +
            (uint64_t)i;
    for (int round = 0; round < 64 && ok; round++) {
        ok &= sweep() == 1 && sentinels_kept();
        ok &= red_zone(pattern) == 1;
        ok &= indirect_sweep() != 0;
    }
    return (void *)(uintptr_t)ok;
}

static void architecture(void)
{
    struct sigaction action, previous = {.sa_handler = SIG_DFL};
    uint64_t pattern[RED_WORDS], results[4] = {0};
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_fault;
    action.sa_flags = SA_SIGINFO;
    require(!sigaction(SIGSEGV, &action, NULL) && !sigaction(SIGBUS, &action, NULL));
    for (int i = 0; i < RED_WORDS; i++)
        pattern[i] = 0x5c5c000000000000ull + (uint64_t)i;

    check("every register across calls, branches and indirect transfers",
          sweep() == 1 && sentinels_kept());
    check("every register across a syscall",
          sweep_syscall() == (uint64_t)getpid() && sentinels_kept());
    check("the red zone across a syscall, a rewrite and an indirect jump",
          red_zone(pattern) == 1);
    landed = 0;
    check("an indirect jump and call through each register",
          indirect_sweep() == 0x7fff7fff);
    check("RIP-relative forms name the application's datum",
          rip_relative(results) == 1 && results[0] == (uint64_t)&datum &&
              results[1] == 0x0d0d0d0d0d0d0d0dull && results[2] == 0x1235 &&
              results[3] == 0x1235);

    /* A fault on an ordinary base register: the frame holds the
     * application's registers and the repaired one is what the retry uses. */
    memset(&fault, 0, sizeof(fault));
    fault.repair = &datum;
    uint64_t loaded = fault_access(0x10000);
    check("fault on a base register: frame",
          fault.seen == 1 && fault.rip == (uint64_t)fault_access_pc &&
              fault.address == 0x10000 && fault.registers[F_RDI] == 0x10000);
    check("fault on a base register: resume", loaded == datum);

    /* A faulting RIP-relative access reports the application's address. */
    memset(&fault, 0, sizeof(fault));
    require(!mprotect(guarded, 4096, PROT_NONE));
    loaded = rip_fault();
    check("faulting RIP-relative access: original PC and address",
          fault.seen == 1 && fault.rip == (uint64_t)rip_fault_pc &&
              fault.address == (uint64_t)guarded && !loaded);

    void *target = pure_leaf;
    faulting_transfer("a faulting call through memory", mem_call, mem_call_pc, 0x10000,
                      &target);
    faulting_transfer("a faulting jump through memory", mem_jump, mem_jump_pc, 0x10000,
                      &target);
    /* The last fault left this page accessible. */
    guarded[0] = (uint64_t)pure_leaf;
    require(!mprotect(guarded, 4096, PROT_NONE));
    faulting_transfer("a faulting call through RIP-relative memory", rip_call, rip_call_pc,
                      (uint64_t)guarded, NULL);
    require(!sigaction(SIGSEGV, &previous, NULL) && !sigaction(SIGBUS, &previous, NULL));

    interrupt_returns();

    pthread_t threads[2];
    int all = 1;
    for (uintptr_t i = 0; i < 2; i++)
        require(!pthread_create(&threads[i], NULL, shape_thread, (void *)(i + 1)));
    for (int i = 0; i < 2; i++) {
        void *result;
        require(!pthread_join(threads[i], &result));
        all &= result != NULL;
    }
    check("threads sharing the writable page keep their own values", all);

    memcpy(storm_pattern, pattern, sizeof(storm_pattern));
    pthread_t sender = storm_start(on_storm);
    uint64_t survived = storm_loop();
    require(!pthread_join(sender, NULL));
    check("signals while a loop holds registers and the red zone live",
          survived == 1 && storm_acked == STORM_SIGNALS && !storm_bad);
}
#endif

int main(void)
{
    sb_begin();
    architecture();
    return sb_end();
}
