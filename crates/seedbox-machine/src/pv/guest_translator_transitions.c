/* Exercise Linux transitions with and without the PV translator. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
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
#if defined(__aarch64__)
#include "dynamic.h"
#else
#include "amd64.h"
#define SB_STATS SB_AMD64_STATS
#define SB_STATS_BYTES SB_AMD64_STATS_BYTES
#endif

#define check(test) do { if (!(test)) { \
    fprintf(stderr, "transition check at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

#if defined(__aarch64__)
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

__asm__(".pushsection .text.landing,\"ax\"\n"
        ".balign 4\n"
        "landing: adr x0, .\n"
        "br x9\n"
        ".popsection\n");
extern const uint32_t landing[];

/* A branch ignores the top byte of a user address, and the PC it leaves
 * does not have it. */
static void tagged_branches(void)
{
    for (unsigned long tag = 0; tag < 256; tag += 85) {
        unsigned long target = (uintptr_t)landing | tag << 56, pc[3];
#define BRANCH(insn, out) \
    __asm__ volatile("adr x9, 1f\n" insn " %1\n1: mov %0, x0" \
                     : "=r"(out) : "r"(target) : "x0", "x9", "x30")
        BRANCH("br", pc[0]);
        BRANCH("blr", pc[1]);
        BRANCH("ret", pc[2]);
        for (int i = 0; i < 3; i++)
            check(pc[i] == (uintptr_t)landing);
    }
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

#else
static void system_registers(void)
{
    uint32_t lo, hi;
    uint64_t aux = UINT64_MAX;
    __asm__ volatile("rdtsc" : "=a"(lo), "=d"(hi));
    uint64_t first = ((uint64_t)hi << 32) | lo;
    __asm__ volatile("rdtscp" : "=a"(lo), "=d"(hi), "+c"(aux));
    uint64_t last = ((uint64_t)hi << 32) | lo;
    check(first && last > first && !aux);
}
#endif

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
 * exec or exit_group kills it, or may already own a live cache. */
struct sibling_pipes {
    int wait_fd;
    int ready_fd;
};

static void *sibling(void *arg)
{
    struct sibling_pipes *p = arg;
    char byte = 'R';
    if (p->ready_fd >= 0 && write(p->ready_fd, &byte, 1) != 1)
        _exit(5);
    if (read(p->wait_fd, &byte, 1) == 0)
        _exit(4);
    return NULL;
}

static void replace_group(char **args, int replace, int sync)
{
    pid_t pid = fork();
    if (!pid) {
        pthread_t thread;
        int wait_pipe[2], ready_pipe[2] = {-1, -1};
        check(!pipe2(wait_pipe, O_CLOEXEC));
        if (sync)
            check(!pipe2(ready_pipe, O_CLOEXEC));
        struct sibling_pipes pipes = {.wait_fd = wait_pipe[0], .ready_fd = ready_pipe[1]};
        check(!pthread_create(&thread, NULL, sibling, &pipes));
        if (sync) {
            char byte;
            check(read(ready_pipe[0], &byte, 1) == 1 && byte == 'R');
        }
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
#if defined(__aarch64__)
    tagged_branches();
#endif
    if (argc == 2) {
        check(geteuid() == 1000 && translated() == (argv[1][0] == '1'));
        check(open(argv[0], O_RDONLY) == -1 && errno == EACCES);
        return 0;
    }
#if defined(__aarch64__)
    floating_point();
    mops();
#endif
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
    replace_group(args, 0, 0);
    replace_group(args, 1, 0);
    replace_group(args, 0, 1);
    replace_group(args, 1, 1);
    puts("DYNAMIC TRANSITIONS");
    return 0;
}
