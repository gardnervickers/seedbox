/* Exercise Linux transitions both natively and through the ARM64 dispatcher. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>
#include "dynamic.h"

#define check(test) do { if (!(test)) { \
    fprintf(stderr, "transition check at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

/* The PV clock advances at kernel accounting points. Bound both trapped
 * reads by ordinary reads in the same straight-line sequence. */
static void system_registers(void)
{
    unsigned long first, a, b, last;
    __asm__ volatile("mrs %0, cntvct_el0\n"
                     "mrs x16, cntvct_el0\n"
                     "mrs x18, cntvct_el0\n"
                     "mov %1, x16\n"
                     "mov %2, x18\n"
                     "mrs %3, cntvct_el0"
                     : "=&r"(first), "=&r"(a), "=&r"(b), "=r"(last) :: "x16", "x18");
    check(first && first <= a && a <= b && b <= last);
    __asm__ volatile("mrs %0, id_aa64pfr0_el1\n"
                     "mrs x16, id_aa64pfr0_el1\n"
                     "mrs x18, id_aa64pfr0_el1\n"
                     "mov %1, x16\n"
                     "mov %2, x18"
                     : "=&r"(first), "=&r"(a), "=r"(b) :: "x16", "x18");
    check(first && a == first && b == first);
}

extern const uint32_t divide[];
static volatile sig_atomic_t trapped;

static void fp_fault(int sig, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    if (sig != SIGFPE || (info->si_code != FPE_FLTDIV && info->si_code != FPE_FLTUNK) ||
        info->si_addr != divide || uc->uc_mcontext.pc != (uintptr_t)divide)
        _exit(81);
    trapped++;
    uc->uc_mcontext.pc += 4;
}

static void floating_point(void)
{
    struct sigaction sa = {.sa_sigaction = fp_fault, .sa_flags = SA_SIGINFO};
    sigemptyset(&sa.sa_mask);
    check(!sigaction(SIGFPE, &sa, NULL));
    const unsigned long dze = 1 << 9;
    unsigned long saved, enabled;
    __asm__ volatile("mrs %0, fpcr" : "=r"(saved));
    __asm__ volatile("msr fpcr, %1\nmrs %0, fpcr" : "=r"(enabled) : "r"(saved | dze));
    if (enabled & dze) {
        __asm__ volatile("fmov d0, #1.0\nfmov d1, xzr\n"
                         ".global divide\ndivide: fdiv d0, d0, d1" ::: "v0", "v1");
        check(trapped == 1);
    }
    __asm__ volatile("msr fpcr, %0" :: "r"(saved));
    puts(trapped ? "FP trap recovered" : "SKIP FP trap (FPCR.DZE unavailable)");
}

/* Enter the main or last instruction in the other implementation's format.
 * Linux must rewind by one or two original words and re-execute the prologue.
 * Its C flag proves the restart. Dispatch borrows all three copy operands. */
__asm__(".pushsection .text.mops,\"ax\"\n"
        ".arch_extension mops\n"
        ".balign 4\n"
        "run_mops: mov x16, x0\n"
        "mov x18, x1\n"
        "mov x17, x4\n"
        "mov x4, #90\n"
        "msr nzcv, x2\n"
        "cbnz x17, 4f\n"
        "cbz x3, 1f\n"
        "tbz x3, #0, 3f\n"
        "b 2f\n"
        "1: setp [x16]!, x18!, x4\n"
        "2: setm [x16]!, x18!, x4\n"
        "3: sete [x16]!, x18!, x4\n"
        "b 8f\n"
        "4: cbz x3, 5f\n"
        "tbz x3, #0, 7f\n"
        "b 6f\n"
        "5: cpyp [x16]!, [x17]!, x18!\n"
        "6: cpym [x16]!, [x17]!, x18!\n"
        "7: cpye [x16]!, [x17]!, x18!\n"
        "8: mrs x0, nzcv\n"
        "cbz x18, 9f\n"
        "mov x0, #-1\n"
        "9: ret\n"
        ".popsection\n");
extern unsigned long run_mops(void *, long, unsigned long, int, const void *);

static void rewind_mops(const unsigned char *source)
{
    unsigned char buf[66];
    unsigned long carry = 1UL << 29, flags = 0;
    for (int stage = 0; stage <= 2; stage++) {
        memset(buf, 0, sizeof(buf));
        /* Option A has C clear, an end pointer and a negative count.
         * Option B has C set, a start pointer and a positive count. */
        unsigned long input = stage ? (flags ^ carry) & carry : 0;
        int end = stage && !input;
        unsigned long result = run_mops(buf + (end ? 65 : 1), end ? -64 : 64, input, stage,
                                        source && end ? source + 64 : source);
        check(result != ~0UL);
        if (!stage)
            flags = result & carry;
        check((result & carry) == flags && !buf[0] && !buf[65]);
        for (int j = 1; j <= 64; j++)
            check(buf[j] == (source ? source[j - 1] : 90));
    }
}

static void mops(void)
{
    if (!(getauxval(AT_HWCAP2) & HWCAP2_MOPS)) {
        puts("SKIP MOPS (HWCAP2_MOPS unavailable)");
        return;
    }
    unsigned char source[64];
    for (unsigned i = 0; i < sizeof(source); i++)
        source[i] = i + 1;
    rewind_mops(NULL);
    rewind_mops(source);
    puts("MOPS rewind recovered");
}

static void wait_success(pid_t child)
{
    int status;
    check(child > 0 && waitpid(child, &status, 0) == child);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static int translated(void)
{
    uint64_t stats[SB_STATS_BYTES / 8];
    int rc = prctl(SB_STATS, stats, sizeof(stats), 0, 0);
    check(!rc || errno == EINVAL);
    return !rc;
}

static void vfork_exec(char **args)
{
    char *env[] = {NULL};
    pid_t pid = vfork();
    if (!pid) {
        execve("/missing", args, env);
        _exit(errno == ENOENT ? 0 : 1);
    }
    wait_success(pid);
    pid = vfork();
    if (!pid) {
        execve(args[0], args, env);
        _exit(2);
    }
    wait_success(pid);
}

/* A new sibling may still be waiting to make its first user return when
 * exec or exit_group kills it. If scheduled, it waits on the open pipe. */
static int sibling(void *arg)
{
    char byte;
    ssize_t n = read(*(int *)arg, &byte, 1);
    return n == 0;
}

static void replace_group(char **args, int replace)
{
    pid_t pid = fork();
    if (!pid) {
        static _Alignas(16) char stack[65536];
        int fd[2];
        check(!pipe2(fd, O_CLOEXEC));
        check(clone(sibling, stack + sizeof(stack), CLONE_VM | CLONE_THREAD | CLONE_SIGHAND,
                    &fd[0]) > 0);
        if (replace) {
            execv(args[0], args);
            _exit(3);
        }
        _exit(0);
    }
    wait_success(pid);
}

int main(int argc, char **argv)
{
    setbuf(stdout, NULL);
    system_registers();
    if (argc == 2) {
        check(geteuid() == 1000 && translated() == (argv[1][0] == '1'));
        check(open(argv[0], O_RDONLY) == -1 && errno == EACCES);
        return 0;
    }
    floating_point();
    mops();
    check(!setuid(1000));
    uint32_t period;
    int settings = open("/settings", O_RDONLY);
    check(settings >= 0 && read(settings, &period, sizeof(period)) == sizeof(period));
    check(!close(settings));
    int active = period != 0;
    check(translated() == active);
    char *args[] = {"/execute-only", active ? "1" : "0", NULL};
    vfork_exec(args);
    check(translated() == active);
    replace_group(args, 0);
    replace_group(args, 1);
    puts("DYNAMIC TRANSITIONS");
    return 0;
}
