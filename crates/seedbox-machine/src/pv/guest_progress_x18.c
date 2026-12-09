/* Public PV application-state contract for X18 on ARM64, where the progress
 * client keeps each block's budget in X18 and the application's own X18 in
 * thread-local storage. The application must see only its own value: live
 * across blocks, in conditional and indirect branches on it, in signal frames
 * and after sigreturn, in new threads and a forked child.
 *
 * The client renames X18 in the instructions that name it to a register the
 * block is about to overwrite, or to one the block does not name, and falls
 * back to swapping the budget out around them. Each routine below is one of
 * those shapes, with a fault at every instruction where the handler could see
 * the borrowed register or a stale X18. `cbz xzr` (always taken; the translator
 * follows a plain `b` into the same block) ends a set-up block, so the block
 * under test starts at local label 0. No pacing is involved. */
#if defined(__aarch64__)
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>

static int failures, checks;
static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "X18 FAIL %s\n", what);
        failures++;
    }
}

/* x18 survives many blocks (loop with a branch per iteration). */
static uint64_t loop_x18(uint64_t start, uint64_t n)
{
    uint64_t out;
    __asm__ volatile("mov x18, %1\n"
                     "1: add x18, x18, #3\n"
                     "   sub %2, %2, #1\n"
                     "   cbnz %2, 1b\n"
                     "   mov %0, x18\n"
                     : "=r"(out), "+r"(start), "+r"(n)
                     :
                     : "x18", "cc");
    return out;
}

/* A block that writes x18 and ends in cbz/cbnz/tbz/tbnz on it. */
static int branch_x18(uint64_t v, int kind)
{
    int r;
    switch (kind) {
    case 0:
        __asm__ volatile("mov x18, %1\n cbz x18, 1f\n mov %w0, #2\n b 2f\n1: mov %w0, #1\n2:\n"
                         : "=r"(r) : "r"(v) : "x18");
        break;
    case 1:
        __asm__ volatile("mov x18, %1\n cbnz x18, 1f\n mov %w0, #2\n b 2f\n1: mov %w0, #1\n2:\n"
                         : "=r"(r) : "r"(v) : "x18");
        break;
    case 2:
        __asm__ volatile("mov x18, %1\n tbz x18, #5, 1f\n mov %w0, #2\n b 2f\n1: mov %w0, #1\n2:\n"
                         : "=r"(r) : "r"(v) : "x18");
        break;
    default:
        __asm__ volatile("mov x18, %1\n tbnz w18, #5, 1f\n mov %w0, #2\n b 2f\n1: mov %w0, #1\n2:\n"
                         : "=r"(r) : "r"(v) : "x18");
        break;
    }
    return r;
}

/* Only the branch reads x18: no window, the value must come from earlier blocks. */
static int branch_only(uint64_t v)
{
    int r;
    __asm__ volatile("mov x18, %1\n b 0f\n0: cbz x18, 1f\n mov %w0, #2\n b 2f\n1: mov %w0, #1\n2:\n"
                     : "=r"(r) : "r"(v) : "x18");
    return r;
}

static int target_one(void) { return 41; }
static int target_two(void) { return 42; }

static int blr_x18(int (*f)(void))
{
    int r;
    __asm__ volatile("mov x18, %1\n blr x18\n mov %w0, w0\n"
                     : "=r"(r) : "r"(f)
                     : "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10",
                       "x11", "x12", "x13", "x14", "x15", "x16", "x17", "x18", "x30",
                       "memory");
    return r;
}

static uint64_t br_x18(void)
{
    uint64_t r;
    __asm__ volatile("adr x18, 1f\n mov %0, #7\n br x18\n mov %0, #9\n1:\n"
                     : "=&r"(r) : : "x18");
    return r;
}

/* Every way a block ends, each block adding one to memory once per entry.
 * The charge's exhaustion stub is the block's cold tail, after its last exit:
 * a final exit placed after the tail would run the stub on every entry and
 * repeat the block. Blocks end in a conditional branch that falls through, one
 * that is taken, a direct call, an indirect call, a return, a syscall with a
 * constant number, one with a number set at run time, and an indirect jump. */
static uint64_t block_ends(uint64_t n)
{
    uint64_t count = 0, number = SYS_getpid;
#define COUNT_ONE "ldr x9, [%[count]]\n add x9, x9, #1\n str x9, [%[count]]\n"
    __asm__ volatile("0: " COUNT_ONE " cbz %[n], 9f\n"
                     COUNT_ONE " cmp %[n], #0\n b.ne 1f\n brk #0\n"
                     "1: " COUNT_ONE " bl 5f\n"
                     COUNT_ONE " adr x11, 5f\n blr x11\n"
                     COUNT_ONE " mov x8, #172\n svc #0\n"
                     COUNT_ONE " mov x8, %[number]\n svc #0\n"
                     COUNT_ONE " adr x10, 2f\n br x10\n"
                     "2: sub %[n], %[n], #1\n b 0b\n"
                     "5: " COUNT_ONE " ret\n"
                     "9:\n"
                     : [n] "+r"(n)
                     : [count] "r"(&count), [number] "r"(number)
                     : "x0", "x8", "x9", "x10", "x11", "x30", "memory", "cc");
#undef COUNT_ONE
    return count;
}

/* Signals. */
static volatile uint64_t seen_x18;
static void on_usr1(int sig, siginfo_t *info, void *uc_)
{
    ucontext_t *uc = uc_;
    seen_x18 = uc->uc_mcontext.regs[18];
    /* Clobber x18 in the handler; the interrupted code must get the frame's
     * (modified) value back. */
    __asm__ volatile("mov x18, #1234\n add x18, x18, #1\n" : : : "x18");
    uc->uc_mcontext.regs[18] = seen_x18 + 1;
}

static uint64_t signal_x18(uint64_t v)
{
    uint64_t out;
    long tid = syscall(SYS_gettid);
    register long x0 __asm__("x0") = getpid();
    register long x1 __asm__("x1") = tid;
    register long x2 __asm__("x2") = SIGUSR1;
    register long x8 __asm__("x8") = SYS_tgkill;
    __asm__ volatile("mov x18, %5\n svc #0\n mov %0, x18\n"
                     : "=r"(out), "+r"(x0)
                     : "r"(x1), "r"(x2), "r"(x8), "r"(v)
                     : "x18", "memory");
    return out;
}

static volatile uint64_t fault_x18;
static void on_segv(int sig, siginfo_t *info, void *uc_)
{
    ucontext_t *uc = uc_;
    fault_x18 = uc->uc_mcontext.regs[18];
    uc->uc_mcontext.pc += 4; /* skip the faulting load */
}

static uint64_t fault_in_window(uint64_t bad)
{
    uint64_t out;
    __asm__ volatile("mov x18, %1\n add x18, x18, #8\n ldr x0, [x18]\n add x18, x18, #1\n mov %0, x18\n"
                     : "=r"(out) : "r"(bad) : "x0", "x18", "memory");
    return out;
}


/* ---- Window shapes: renamed (borrowed) users and write-first windows. ----
 * Each routine takes x0 = uint64_t io[8]. `cbz xzr` (always taken; DynamoRIO
 * follows a plain `b` into the same block) ends the setup block, so the block
 * under test starts at local label 0. */
#include <sys/mman.h>
#include <sys/wait.h>
extern char f_c1[], f_c2[], f_d1[], f_d2[], f_e1[], f_e2[], f_f1[], f_g1[], f_h1[], f_i1[], f_j1[];
void s_a(uint64_t *io), s_c(uint64_t *io), s_d(uint64_t *io), s_e(uint64_t *io),
    s_e2(uint64_t *io), s_f(uint64_t *io), s_g(uint64_t *io), s_h(uint64_t *io), s_i(uint64_t *io), s_j(uint64_t *io),
    s_k(uint64_t *io);
uint64_t s_loop(uint64_t *io, uint64_t n);
__asm__(".text\n .global s_a, s_c, s_d, s_e, s_e2, s_f, s_g, s_h, s_i, s_j, s_k, s_loop\n"
        " .global f_c1, f_c2, f_d1, f_d2, f_e1, f_e2, f_f1, f_g1, f_h1, f_i1, f_j1\n"
        /* One user that reads x18 and writes another register: no fault possible. */
        "s_a:\n ldr x18, [x0]\n cbz xzr, 0f\n"
        "0: mov x3, #0x333\n add x3, x18, #5\n cbz xzr, 1f\n"
        "1: str x3, [x0, #8]\n mov x4, x18\n str x4, [x0, #16]\n"
        "   mov w5, w18\n str x5, [x0, #24]\n ret\n"
        /* Two loads based on x18: the second one's destination stands in. */
        "s_c:\n ldr x18, [x0]\n mov x4, #0x444\n mov x5, #0x555\n cbz xzr, 0f\n"
        "0:\n"
        "f_c1: ldr x4, [x18]\n"
        "f_c2: ldr x5, [x18, #8]\n"
        "   cbz xzr, 1f\n"
        "1: stp x4, x5, [x0, #8]\n mov x6, x18\n str x6, [x0, #24]\n ret\n"
        /* First user loads x18, second loads through it. */
        "s_d:\n ldr x18, [x0]\n ldr x1, [x0, #8]\n mov x2, #0x222\n cbz xzr, 0f\n"
        "0:\n"
        "f_d1: ldr x18, [x1]\n"
        "f_d2: ldr x2, [x18, #16]\n"
        "   cbz xzr, 1f\n"
        "1: str x2, [x0, #16]\n mov x3, x18\n str x3, [x0, #24]\n ret\n"
        /* Read-modify-write, a store through x18, then a later instruction's
         * destination (x6) stands in. */
        "s_e:\n ldr x18, [x0]\n ldr x1, [x0, #8]\n mov x6, #0x666\n cbz xzr, 0f\n"
        "0: add x18, x18, #8\n"
        "f_e1: str x18, [x18]\n"
        "f_e2: ldr x6, [x1]\n"
        "   cbz xzr, 1f\n"
        "1: str x6, [x0, #16]\n mov x3, x18\n str x3, [x0, #24]\n ret\n"
        /* Write first, no memory access, a later destination (x7) stands in. */
        "s_e2:\n ldr x1, [x0, #8]\n mov x7, #0x777\n cbz xzr, 0f\n"
        "0: mov x18, x1\n cmp x18, #5\n mov x7, #9\n cset x3, eq\n cbz xzr, 1f\n"
        "1: stp x3, x7, [x0, #16]\n mov x4, x18\n str x4, [x0, #32]\n ret\n"
        /* Write first, then a compare and a conditional branch: a window. */
        "s_f:\n ldr x18, [x0]\n ldr x1, [x0, #8]\n ldr x2, [x0, #16]\n cbz xzr, 0f\n"
        "0:\n"
        "f_f1: ldr x18, [x1]\n"
        "   cmp x18, x2\n b.ne 1f\n mov x3, #1\n b 2f\n"
        "1: mov x3, #2\n"
        "2: str x3, [x0, #24]\n mov x4, x18\n str x4, [x0, #32]\n ret\n"
        /* A load through x18 with writeback into its own destination's block. */
        "s_g:\n ldr x18, [x0]\n mov x4, #0x444\n cbz xzr, 0f\n"
        "0:\n"
        "f_g1: ldr x4, [x18], #8\n"
        "   add x5, x18, #1\n cbz xzr, 1f\n"
        "1: stp x4, x5, [x0, #8]\n mov x6, x18\n str x6, [x0, #24]\n ret\n"
        /* Stored through itself, no register dead: one the block does not name
         * (x0) is lent and reloaded. */
        "s_h:\n ldr x18, [x0]\n mov x1, #0x111\n mov x2, #0x212\n cbz xzr, 0f\n"
        "0:\n"
        "f_h1: str x18, [x18]\n"
        "   cbz xzr, 1f\n"
        "1: mov x3, x18\n str x3, [x0, #8]\n ret\n"
        /* Two writes of x18 with a load through it between them. */
        "s_i:\n ldr x18, [x0]\n mov x4, #0x444\n cbz xzr, 0f\n"
        "0: add x18, x18, #1\n"
        "f_i1: ldr x4, [x18]\n"
        "   add x18, x18, #2\n cbz xzr, 1f\n"
        "1: str x4, [x0, #8]\n mov x3, x18\n str x3, [x0, #16]\n ret\n"
        /* A first write of x18 with an instruction DynamoRIO rewrites (adr) among
         * the users: a window, opened without a load. */
        "s_j:\n ldr x18, [x0]\n ldr x1, [x0, #8]\n cbz xzr, 0f\n"
        "0:\n"
        "f_j1: ldr x18, [x1]\n"
        "   adr x3, 0b\n add x4, x18, #1\n cbz xzr, 1f\n"
        "1: stp x3, x4, [x0, #16]\n mov x5, x18\n str x5, [x0, #32]\n ret\n"
        /* x18 together with x28 and x23, one of which DynamoRIO steals. */
        "s_k:\n stp x28, x23, [sp, #-16]!\n ldr x18, [x0]\n mov x28, #0x2800\n mov x23, #0x23\n"
        "   cbz xzr, 0f\n"
        "0: add x3, x18, x28\n add x18, x3, x23\n cbz xzr, 1f\n"
        "1: mov x4, x18\n stp x3, x4, [x0, #8]\n ldp x28, x23, [sp], #16\n ret\n"
        /* Every shape in one loop; returns a checksum. x0 = io (two words of
         * scratch memory at io[4]), x1 = iterations. */
        "s_loop:\n mov x9, #0\n add x18, x0, #32\n mov x10, #1\n"
        "0: add x3, x18, #8\n"            /* own destination, no fault */
        "   add x9, x9, x3\n cbz x1, 9f\n"
        "   str x10, [x18]\n ldr x4, [x18]\n" /* store through, load through */
        "   add x9, x9, x4\n tbnz x1, #63, 9f\n"
        "   mov x11, x18\n mov x18, x10\n add x18, x18, #2\n mov x10, x18\n" /* writes */
        "   cmp x10, #0\n b.eq 9f\n"
        "   mov x18, x11\n sub x1, x1, #1\n cbnz x1, 0b\n"
        "9: eor x0, x9, x18\n ret\n");

static struct {
    char *pc; /* expected faulting instruction; NULL: not armed */
    uint64_t regs[31];
    int seen, edit;
    uint64_t new18, newreg;
    int reg;
} fault;
static void on_fault(int sig, siginfo_t *info, void *uc_)
{
    ucontext_t *uc = uc_;
    fault.seen += (char *)uc->uc_mcontext.pc == fault.pc;
    memcpy(fault.regs, uc->uc_mcontext.regs, sizeof(fault.regs));
    if (fault.edit) {
        uc->uc_mcontext.regs[18] = fault.new18;
        uc->uc_mcontext.regs[fault.reg] = fault.newreg;
    }
    /* Clobber x18 and the low registers here: only the frame matters. */
    __asm__ volatile("mov x18, #77\n mov x2, #78\n mov x4, #79\n mov x5, #80\n mov x6, #81\n"
                     : : : "x18", "x2", "x4", "x5", "x6");
    uc->uc_mcontext.pc += 4;
}
static void arm(char *pc)
{
    memset(&fault, 0, sizeof(fault));
    fault.pc = pc;
}

static uint64_t loop_expect(uint64_t *io, uint64_t n)
{
    uint64_t sum = 0, x18 = (uint64_t)(io + 4), x10 = 1;
    while (1) {
        sum += x18 + 8;
        if (n == 0)
            break;
        sum += x10;
        x10 += 2;
        if (--n == 0)
            break;
    }
    return sum ^ x18;
}

static void *shape_thread(void *arg)
{
    uint64_t io[8] = { 0 };
    uint64_t n = 2000 + (uintptr_t)arg;
    int ok = 1;
    for (int i = 0; i < 4; i++)
        ok &= s_loop(io, n) == loop_expect(io, n);
    return (void *)(uintptr_t)ok;
}

static void shapes(void)
{
    uint64_t io[8];
    uint64_t mem[4] = { 0x1111, 0x2222, 0x3333, 0x4444 };
    char *pages = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    mprotect(pages + 4096, 4096, PROT_NONE);
    uint64_t *edge = (uint64_t *)(pages + 4096 - 8); /* [edge] readable, [edge + 8] not */
    *edge = 0xed6e;
    uint64_t bad = 0x40;
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = on_fault;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &sa, NULL);

    memset(io, 0, sizeof(io)); io[0] = 0xabc0000000000100ull;
    s_a(io);
    check("add x3,x18,#5; mov x4,x18; mov w5,w18", io[1] == io[0] + 5 && io[2] == io[0] && io[3] == 0x100);

    memset(io, 0, sizeof(io)); io[0] = (uint64_t)mem; arm(NULL);
    s_c(io);
    check("two loads through x18", io[1] == 0x1111 && io[2] == 0x2222 && io[3] == (uint64_t)mem);
    memset(io, 0, sizeof(io)); io[0] = bad; arm(f_c1);
    s_c(io);
    check("fault in first load through x18: frame",
          fault.seen == 1 && fault.regs[18] == bad && fault.regs[4] == 0x444 && fault.regs[5] == 0x555);
    memset(io, 0, sizeof(io)); io[0] = (uint64_t)edge; arm(f_c2);
    s_c(io);
    check("fault in second load through x18: frame",
          fault.seen == 1 && fault.regs[18] == (uint64_t)edge && fault.regs[4] == 0xed6e &&
          fault.regs[5] == 0x555);
    check("fault in second load through x18: resume",
          io[1] == 0xed6e && io[2] == 0x555 && io[3] == (uint64_t)edge);
    memset(io, 0, sizeof(io)); io[0] = bad; arm(f_c1);
    fault.edit = 1; fault.new18 = (uint64_t)mem; fault.reg = 4; fault.newreg = 0x4e4;
    s_c(io);
    check("handler edits x18 and x4 at a fault in a renamed load",
          fault.seen == 1 && io[1] == 0x4e4 && io[2] == 0x2222 && io[3] == (uint64_t)mem);

    uint64_t *chain[1] = { mem };
    memset(io, 0, sizeof(io)); io[0] = 0x1801; io[1] = (uint64_t)chain; arm(NULL);
    s_d(io);
    check("ldr x18,[x1]; ldr x2,[x18,#16]", io[2] == 0x3333 && io[3] == (uint64_t)mem);
    memset(io, 0, sizeof(io)); io[0] = 0x1801; io[1] = bad; arm(f_d1);
    s_d(io);
    check("fault in ldr x18,[x1]: frame has the old x18",
          fault.seen == 1 && fault.regs[18] == 0x1801 && fault.regs[2] == 0x222);
    uint64_t *badchain[1] = { (uint64_t *)bad };
    memset(io, 0, sizeof(io)); io[0] = 0x1801; io[1] = (uint64_t)badchain; arm(f_d2);
    s_d(io);
    check("fault in ldr x2,[x18,#16]: frame has the new x18",
          fault.seen == 1 && fault.regs[18] == bad && fault.regs[2] == 0x222);
    check("fault in ldr x2,[x18,#16]: resume", io[2] == 0x222 && io[3] == bad);

    uint64_t cell[2] = { 0, 0 };
    memset(io, 0, sizeof(io)); io[0] = (uint64_t)cell - 8; io[1] = (uint64_t)mem; arm(NULL);
    s_e(io);
    check("add x18; str x18,[x18]; ldr x6,[x1]",
          cell[0] == (uint64_t)cell && io[2] == 0x1111 && io[3] == (uint64_t)cell);
    memset(io, 0, sizeof(io)); io[0] = bad; io[1] = (uint64_t)mem; arm(f_e1);
    s_e(io);
    check("fault in str x18,[x18]: frame",
          fault.seen == 1 && fault.regs[18] == bad + 8 && fault.regs[6] == 0x666);
    check("fault in str x18,[x18]: resume", io[2] == 0x1111 && io[3] == bad + 8);
    memset(io, 0, sizeof(io)); io[0] = (uint64_t)cell - 8; io[1] = bad; arm(f_e2);
    s_e(io);
    check("fault in the instruction that ends a borrow: frame",
          fault.seen == 1 && fault.regs[18] == (uint64_t)cell && fault.regs[6] == 0x666);
    check("fault in the instruction that ends a borrow: resume",
          io[2] == 0x666 && io[3] == (uint64_t)cell);

    memset(io, 0, sizeof(io)); io[1] = 5;
    s_e2(io);
    check("mov x18,x1; cmp x18,#5; mov x7,#9", io[2] == 1 && io[3] == 9 && io[4] == 5);

    uint64_t value = 0x77;
    memset(io, 0, sizeof(io)); io[0] = 0x1802; io[1] = (uint64_t)&value; io[2] = 0x77; arm(NULL);
    s_f(io);
    check("ldr x18,[x1]; cmp; b.ne (equal)", io[3] == 1 && io[4] == 0x77);
    io[2] = 0x78;
    s_f(io);
    check("ldr x18,[x1]; cmp; b.ne (not equal)", io[3] == 2 && io[4] == 0x77);
    memset(io, 0, sizeof(io)); io[0] = 0x1802; io[1] = bad; io[2] = 0x1802; arm(f_f1);
    s_f(io);
    check("fault in a window's first write of x18: frame has the old x18",
          fault.seen == 1 && fault.regs[18] == 0x1802);
    check("fault in a window's first write of x18: resume", io[3] == 1 && io[4] == 0x1802);

    memset(io, 0, sizeof(io)); io[0] = (uint64_t)mem; arm(NULL);
    s_g(io);
    check("ldr x4,[x18],#8; add x5,x18,#1",
          io[1] == 0x1111 && io[2] == (uint64_t)mem + 9 && io[3] == (uint64_t)mem + 8);
    memset(io, 0, sizeof(io)); io[0] = bad; arm(f_g1);
    s_g(io);
    check("fault in ldr x4,[x18],#8: frame",
          fault.seen == 1 && fault.regs[18] == bad && fault.regs[4] == 0x444);
    check("fault in ldr x4,[x18],#8: resume", io[1] == 0x444 && io[2] == bad + 1 && io[3] == bad);

    uint64_t self = 0, io2[8] = { 0 };
    memset(io, 0, sizeof(io)); io[0] = (uint64_t)&self; arm(NULL);
    s_h(io);
    check("str x18,[x18]", self == (uint64_t)&self && io[1] == (uint64_t)&self);
    memset(io, 0, sizeof(io)); io[0] = bad; arm(f_h1);
    s_h(io);
    check("fault with a lent register: frame",
          fault.seen == 1 && fault.regs[18] == bad && fault.regs[0] == (uint64_t)io &&
          fault.regs[1] == 0x111 && fault.regs[2] == 0x212);
    check("fault with a lent register: resume", io[1] == bad);
    memset(io, 0, sizeof(io)); io[0] = bad; arm(f_h1);
    fault.edit = 1; fault.new18 = 0x18ed; fault.reg = 0; fault.newreg = (uint64_t)io2;
    s_h(io);
    check("handler edits x18 and the lent register", fault.seen == 1 && io[1] == 0 && io2[1] == 0x18ed);

    memset(io, 0, sizeof(io)); io[0] = (uint64_t)mem - 1; arm(NULL);
    s_i(io);
    check("add x18; ldr x4,[x18]; add x18", io[1] == 0x1111 && io[2] == (uint64_t)mem + 2);
    memset(io, 0, sizeof(io)); io[0] = bad; arm(f_i1);
    s_i(io);
    check("fault between two writes of x18: frame has the first",
          fault.seen == 1 && fault.regs[18] == bad + 1 && fault.regs[4] == 0x444 &&
          fault.regs[0] == (uint64_t)io);
    check("fault between two writes of x18: resume", io[1] == 0x444 && io[2] == bad + 3);

    memset(io, 0, sizeof(io)); io[0] = 0x1803; io[1] = (uint64_t)&value; arm(NULL);
    s_j(io);
    check("ldr x18,[x1]; adr; add x4,x18,#1", io[2] == (uint64_t)f_j1 && io[3] == 0x78 && io[4] == 0x77);
    memset(io, 0, sizeof(io)); io[0] = 0x1803; io[1] = bad; arm(f_j1);
    s_j(io);
    check("fault in a window opened without a load: frame has the old x18",
          fault.seen == 1 && fault.regs[18] == 0x1803);
    check("fault in a window opened without a load: resume", io[3] == 0x1804 && io[4] == 0x1803);

    memset(io, 0, sizeof(io)); io[0] = 0x180000;
    s_k(io);
    check("x18 with x28 and x23", io[1] == 0x182800 && io[2] == 0x182823);

    check("all shapes in a loop", s_loop(io, 30000) == loop_expect(io, 30000));

    pid_t child = fork();
    if (child == 0)
        _exit(s_loop(io, 5000) == loop_expect(io, 5000) ? 0 : 1);
    int status = -1;
    waitpid(child, &status, 0);
    check("fork child", WIFEXITED(status) && WEXITSTATUS(status) == 0);

    pthread_t threads[4];
    for (uintptr_t i = 0; i < 4; i++)
        pthread_create(&threads[i], NULL, shape_thread, (void *)i);
    int all = 1;
    for (int i = 0; i < 4; i++) {
        void *result;
        pthread_join(threads[i], &result);
        all &= result != NULL;
    }
    check("threads run the shapes", all);
    munmap(pages, 8192);
}

/* ---- A fault inside a flushed fragment. ----
 * The block under test runs from a private file mapping and blocks in a load
 * from a page that userfaultfd holds missing, with x18 live and written. A
 * second thread learns of that from the userfaultfd event, discards the code
 * page (the same bytes come back from the file, and a translator drops its
 * copy of the block without stopping the thread inside it), makes the data
 * page inaccessible and closes the userfaultfd, which retries the load: it
 * faults. The frame must show the application's x18 and registers. Events
 * order every step; there is no pacing. */
#include <fcntl.h>
#include <linux/userfaultfd.h>
#include <sys/ioctl.h>
extern char s_fw[], f_fw[], s_fb[], f_fb[], s_fl[], f_fl[], s_fend[];
__asm__(".text\n .global s_fw, f_fw, s_fb, f_fb, s_fl, f_fl, s_fend\n"
        /* A write of x18, the load, then an instruction DynamoRIO rewrites
         * (adr) before the last user: a window. */
        "s_fw:\n ldr x18, [x0]\n ldr x1, [x0, #8]\n mov x2, #0x222\n cbz xzr, 0f\n"
        "0: add x18, x18, #1\n"
        "f_fw: ldr x2, [x1]\n"
        "   adr x3, 0b\n add x4, x18, #1\n cbz xzr, 1f\n"
        "1: stp x2, x4, [x0, #16]\n mov x5, x18\n str x5, [x0, #32]\n ret\n"
        /* Two writes of x18 round the load; the last user's destination (x6)
         * stands in. */
        "s_fb:\n ldr x18, [x0]\n ldr x1, [x0, #8]\n mov x2, #0x222\n mov x6, #0x666\n cbz xzr, 0f\n"
        "0: add x18, x18, #8\n"
        "f_fb: ldr x2, [x1]\n"
        "   add x18, x18, #1\n mov x6, x18\n cbz xzr, 1f\n"
        "1: stp x2, x6, [x0, #16]\n mov x5, x18\n str x5, [x0, #32]\n ret\n"
        /* The load is the last user and stores x18 back through itself: no
         * register is dead, one is lent. */
        "s_fl:\n ldr x18, [x0]\n ldr x1, [x0, #8]\n mov x2, #0x222\n cbz xzr, 0f\n"
        "0: add x18, x18, #8\n"
        "f_fl: ldr x18, [x1, x18]\n"
        "   cbz xzr, 1f\n"
        "1: mov x5, x18\n stp x2, x5, [x0, #16]\n ret\n"
        "s_fend:\n");

static struct {
    int uffd;
    char *code, *page;
} flush;
static void *flusher(void *arg)
{
    struct uffd_msg message;
    (void)arg;
    /* Returns once the other thread is blocked in its load. */
    if (read(flush.uffd, &message, sizeof(message)) != sizeof(message) ||
        message.event != UFFD_EVENT_PAGEFAULT)
        return NULL;
    int ok = madvise(flush.code, 4096, MADV_DONTNEED) == 0;
    ok &= mprotect(flush.page, 4096, PROT_NONE) == 0;
    ok &= close(flush.uffd) == 0;
    return (void *)(uintptr_t)ok;
}

/* Runs the routine at `routine` (fault at `label`) as described above; returns
 * 1 if the fault was seen at the expected pc, 0 if not, -1 if the kernel has
 * no userfaultfd. */
static int flushed_fault(char *routine, char *label, uint64_t *io)
{
    /* User-mode faults only: no privilege needed. */
    flush.uffd = (int)syscall(SYS_userfaultfd, O_CLOEXEC | UFFD_USER_MODE_ONLY);
    struct uffdio_api api = { .api = UFFD_API };
    if (flush.uffd < 0 || ioctl(flush.uffd, UFFDIO_API, &api) != 0)
        return -1;
    flush.page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    struct uffdio_register registration = {
        .range = { (uint64_t)flush.page, 4096 }, .mode = UFFDIO_REGISTER_MODE_MISSING
    };
    int file = memfd_create("x18", 0);
    char text[4096] = { 0 };
    memcpy(text, s_fw, (size_t)(s_fend - s_fw));
    if (flush.page == MAP_FAILED || ioctl(flush.uffd, UFFDIO_REGISTER, &registration) != 0 ||
        file < 0 || write(file, text, sizeof(text)) != sizeof(text))
        return -1;
    flush.code = mmap(NULL, 4096, PROT_READ | PROT_EXEC, MAP_PRIVATE, file, 0);
    close(file);
    if (flush.code == MAP_FAILED)
        return -1;
    pthread_t thread;
    pthread_create(&thread, NULL, flusher, NULL);
    arm(flush.code + (label - s_fw));
    io[1] = (uint64_t)flush.page - (routine == s_fl ? io[0] + 8 : 0);
    ((void (*)(uint64_t *))(flush.code + (routine - s_fw)))(io);
    void *ok;
    pthread_join(thread, &ok);
    munmap(flush.code, 4096);
    munmap(flush.page, 4096);
    return ok != NULL && fault.seen == 1;
}

static int flushed(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = on_fault;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &sa, NULL);
    uint64_t io[8];
    const uint64_t app = 0xabc0000000000100ull;

    memset(io, 0, sizeof(io)); io[0] = app;
    int seen = flushed_fault(s_fw, f_fw, io);
    if (seen < 0)
        return 0;
    check("flushed fragment, fault in a window: frame",
          seen == 1 && fault.regs[18] == app + 1 && fault.regs[2] == 0x222);
    check("flushed fragment, fault in a window: resume",
          io[2] == 0x222 && io[3] == app + 2 && io[4] == app + 1);

    memset(io, 0, sizeof(io)); io[0] = app;
    seen = flushed_fault(s_fb, f_fb, io);
    check("flushed fragment, fault between two renamed writes: frame",
          seen == 1 && fault.regs[18] == app + 8 && fault.regs[6] == 0x666 && fault.regs[2] == 0x222);
    check("flushed fragment, fault between two renamed writes: resume",
          io[2] == 0x222 && io[3] == app + 9 && io[4] == app + 9);

    memset(io, 0, sizeof(io)); io[0] = 0x100;
    seen = flushed_fault(s_fl, f_fl, io);
    check("flushed fragment, fault with a lent register: frame",
          seen == 1 && fault.regs[18] == 0x108 && fault.regs[0] == (uint64_t)io &&
          fault.regs[2] == 0x222);
    check("flushed fragment, fault with a lent register: resume", io[2] == 0x222 && io[3] == 0x108);
    return 1;
}

/* ---- Signals from another thread while a thread exhausts its budget. ----
 * At a budget of one block every block of the loop below runs the exhaustion
 * stub, and a signal from another CPU can land in it. A second thread sends
 * one signal at a time, each after the handler acknowledged the last, then
 * stops the loop. Every frame must show the loop's own x18 (its start plus a
 * multiple of three). On one guest CPU the signaller runs only if the loop
 * keeps charging: a loop resumed with its budget gone would never yield.
 * Futex wakes order every step; there is no pacing. */
#include <linux/futex.h>
enum { STORM_SIGNALS = 20 };
static const uint64_t storm_base = 0x5170000000000000ull;
static volatile uint32_t storm_ready, storm_acked, storm_done;
static volatile uint64_t storm_bad;
static pid_t storm_target;

static void futex_wake(volatile uint32_t *word)
{
    syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
}

static void futex_wait_while(volatile uint32_t *word, uint32_t value)
{
    while (__atomic_load_n(word, __ATOMIC_ACQUIRE) == value)
        syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, value, NULL, NULL, 0);
}

static void on_storm(int sig, siginfo_t *info, void *uc_)
{
    uint64_t seen = ((ucontext_t *)uc_)->uc_mcontext.regs[18];
    (void)sig;
    (void)info;
    if (seen < storm_base || (seen - storm_base) % 3 != 0)
        storm_bad++;
    __atomic_add_fetch(&storm_acked, 1, __ATOMIC_RELEASE);
    futex_wake(&storm_acked);
}

static void *storm_sender(void *arg)
{
    (void)arg;
    futex_wait_while(&storm_ready, 0);
    for (uint32_t sent = 0; sent < STORM_SIGNALS; sent++) {
        syscall(SYS_tgkill, getpid(), storm_target, SIGUSR2);
        futex_wait_while(&storm_acked, sent);
    }
    __atomic_store_n(&storm_done, 1, __ATOMIC_RELEASE);
    return NULL;
}

static int storm(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = on_storm;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR2, &sa, NULL);
    storm_target = (pid_t)syscall(SYS_gettid);
    pthread_t sender;
    pthread_create(&sender, NULL, storm_sender, NULL);
    uint64_t out;
    register uint64_t x0 __asm__("x0") = (uint64_t)&storm_ready;
    register uint64_t x1 __asm__("x1") = FUTEX_WAKE_PRIVATE;
    register uint64_t x2 __asm__("x2") = 1;
    register uint64_t x8 __asm__("x8") = SYS_futex;
    /* x18 is the loop's own from before the wake: no frame sees another. */
    __asm__ volatile("mov x18, %[base]\n"
                     " mov w9, #1\n str w9, [x0]\n svc #0\n"
                     "1: add x18, x18, #3\n"
                     " ldr w9, [%[done]]\n"
                     " cbz w9, 1b\n"
                     " mov %[out], x18\n"
                     : [out] "=&r"(out), "+r"(x0)
                     : [base] "r"(storm_base), [done] "r"(&storm_done), "r"(x1), "r"(x2),
                       "r"(x8)
                     : "x9", "x18", "memory");
    pthread_join(sender, NULL);
    return storm_acked == STORM_SIGNALS && storm_bad == 0 && out > storm_base &&
        (out - storm_base) % 3 == 0;
}

static void *thread_main(void *arg)
{
    uint64_t id = (uint64_t)(uintptr_t)arg;
    uint64_t sum = 0;
    for (int i = 0; i < 200; i++)
        sum += loop_x18(id * 1000000, 100) - id * 1000000;
    return (void *)(uintptr_t)(sum == 200ull * 300);
}

int x18_fixture(void)
{
    check("x18 across many blocks", loop_x18(5, 100000) == 5 + 300000ull);
    check("cbz x18 taken", branch_x18(0, 0) == 1);
    check("cbz x18 not taken", branch_x18(7, 0) == 2);
    check("cbnz x18 taken", branch_x18(7, 1) == 1);
    check("cbnz x18 not taken", branch_x18(0, 1) == 2);
    check("tbz x18 taken", branch_x18(0, 2) == 1);
    check("tbz x18 not taken", branch_x18(32, 2) == 2);
    check("tbnz w18 taken", branch_x18(32, 3) == 1);
    check("tbnz w18 not taken", branch_x18(1ull << 37, 3) == 2);
    check("cbz x18 alone in block, taken", branch_only(0) == 1);
    check("cbz x18 alone in block, not taken", branch_only(3) == 2);
    check("blr x18", blr_x18(target_one) == 41 && blr_x18(target_two) == 42);
    check("br x18", br_x18() == 7);
    check("every block end runs each block once", block_ends(1000) == 9 * 1000 + 1);

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = on_usr1;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR1, &sa, NULL);
    uint64_t after = signal_x18(0xabcdef0012345678ull);
    check("signal frame shows app x18", seen_x18 == 0xabcdef0012345678ull);
    check("sigreturn restores frame x18", after == 0xabcdef0012345679ull);

    sa.sa_sigaction = on_segv;
    sigaction(SIGSEGV, &sa, NULL);
    uint64_t bad = 0x10;
    uint64_t out = fault_in_window(bad);
    check("fault frame shows app x18", fault_x18 == bad + 8);
    check("x18 after fault", out == bad + 9);

    shapes();
    /* Needs userfaultfd, which the PV guest kernel does not have: reported,
     * never counted as checked. */
    int flushes = flushed();
    sa.sa_sigaction = on_segv;
    sigaction(SIGSEGV, &sa, NULL);

    pthread_t threads[4];
    for (uintptr_t i = 0; i < 4; i++)
        pthread_create(&threads[i], NULL, thread_main, (void *)(i + 1));
    int all = 1;
    for (int i = 0; i < 4; i++) {
        void *ok;
        pthread_join(threads[i], &ok);
        all &= ok != NULL;
    }
    check("threads keep their own x18", all);
    check("signals from another thread while exhausting every block", storm());
    if (failures != 0) {
        fprintf(stderr, "X18 failures=%d of %d\n", failures, checks);
        return 86;
    }
    printf("X18=OK CHECKS=%d%s\n", checks, flushes ? "" : " FLUSHED=UNAVAILABLE");
    return 0;
}
#endif
