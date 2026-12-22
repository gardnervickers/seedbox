/* The application's X18 through the public PV factory's launch path on ARM64,
 * where the translator keeps the block credit in W18: live across blocks, in a
 * fault frame and after it, and in each thread. guest_translator_registers.c
 * covers the instruction shapes that name X18. Here too, every way a block can
 * end must run the block once for each entry. */
#if defined(__aarch64__)
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <ucontext.h>

static int failures, checks;
static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "X18 FAIL %s\n", what);
        failures++;
    }
}

/* One block for each of the n iterations. */
static uint64_t loop_x18(uint64_t start, uint64_t n)
{
    uint64_t out;
    __asm__ volatile("mov x18, %1\n"
                     "1: add x18, x18, #3\n sub %2, %2, #1\n cbnz %2, 1b\n"
                     "mov %0, x18\n"
                     : "=r"(out), "+r"(start), "+r"(n) : : "x18");
    return out;
}

/* Each block adds one to memory. They end in a conditional branch that falls
 * through, one that is taken, a direct call, an indirect call, a return, a
 * syscall with a constant number, one with a number set at run time, and an
 * indirect jump. A charge that resumed at the wrong place would repeat or skip
 * a block. */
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

static volatile uint64_t fault_x18;
static void on_fault(int sig, siginfo_t *info, void *context)
{
    mcontext_t *frame = &((ucontext_t *)context)->uc_mcontext;
    (void)sig;
    (void)info;
    fault_x18 = frame->regs[18];
    frame->regs[18] += 100;
    frame->pc += 4; /* skip the faulting load */
    __asm__ volatile("mov x18, #1234" : : : "x18");
}

static uint64_t fault_through_x18(uint64_t bad)
{
    uint64_t out;
    __asm__ volatile("mov x18, %1\n add x18, x18, #8\n ldr x0, [x18]\n"
                     "add x18, x18, #1\n mov %0, x18\n"
                     : "=r"(out) : "r"(bad) : "x0", "x18", "memory");
    return out;
}

static void *thread_main(void *start)
{
    int ok = 1;
    for (int i = 0; i < 200; i++)
        ok &= loop_x18((uintptr_t)start, 100) == (uintptr_t)start + 300;
    return (void *)(uintptr_t)ok;
}

int x18_fixture(void)
{
    check("x18 across many blocks", loop_x18(5, 100000) == 5 + 300000);
    check("every block end runs each block once", block_ends(1000) == 9 * 1000 + 1);

    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_fault;
    action.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &action, NULL);
    uint64_t after = fault_through_x18(0x10);
    check("a fault frame holds the application's x18", fault_x18 == 0x18);
    check("the handler's x18 is restored", after == 0x18 + 101);

    pthread_t threads[4];
    int all = 1;
    for (uintptr_t i = 0; i < 4; i++)
        all &= !pthread_create(&threads[i], NULL, thread_main, (void *)((i + 1) * 1000000));
    for (int i = 0; all && i < 4; i++) {
        void *ok;
        pthread_join(threads[i], &ok);
        all &= ok != NULL;
    }
    check("threads keep their own x18", all);
    if (failures) {
        fprintf(stderr, "X18 failures=%d of %d\n", failures, checks);
        return 86;
    }
    printf("X18=OK CHECKS=%d\n", checks);
    return 0;
}
#endif
