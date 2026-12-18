/* Count a region whose first instruction straddles a page. One block
 * branches to it, two per iteration reach JNZ, and one reads the total. */
#define _GNU_SOURCE
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <ucontext.h>
#include <unistd.h>
#include "amd64.h"

struct stats {
    uint64_t charges, compiled, hits, links, resets, draws, pieces, debits;
};
_Static_assert(sizeof(struct stats) == SB_AMD64_STATS_BYTES, "stats layout");

extern long region(int, struct stats *, unsigned long);
__asm__(".text\n"
        "region: mov $157,%eax\n" /* __NR_prctl */
        "xor %r10d,%r10d\n"
        "xor %r8d,%r8d\n"
        "syscall\n"
        "jmp 1f\n"
        ".balign 4096\n"
        ".fill 4093,1,0x90\n"
        "1: mov $100,%r8d\n"
        "2: .rept 65\n"
        "nop\n"
        ".endr\n"
        "dec %r8d\n"
        "jnz 2b\n"
        "lea 64(%rsi),%rsi\n"
        "mov $157,%eax\n"
        "syscall\n"
        "ret\n");

#define TEXT1(x) #x
#define TEXT(x) TEXT1(x)
#define QUERY "mov $157,%eax\nxor %r10d,%r10d\nxor %r8d,%r8d\nsyscall\n"

extern void fault_region(int, struct stats *, unsigned long, void *);
extern void measure_fault(int, siginfo_t *, void *);
extern void recovered(void);
extern long repeated(int, struct stats *, unsigned long);
volatile struct stats handler_stats;
unsigned char output[700];
static unsigned char *volatile fault_pc;

/* Take the second sample before any handler branch. The three debits are
 * the indirect jump, the faulting block and entry into the handler. */
__asm__(".text\n"
        "fault_region: mov %rcx,%r9\n"
        QUERY
        "jmp *%r9\n"
        "recovered: ret\n"
        "measure_fault: push %rdx\n"
        "lea handler_stats(%rip),%rsi\n"
        "mov $" TEXT(SB_AMD64_STATS) ",%edi\n"
        "mov $" TEXT(SB_AMD64_STATS_BYTES) ",%edx\n"
        QUERY
        "pop %rdi\n"
        "jmp repair\n"

        /* REP STOSB spans three pieces of one straight-line block. */
        "repeated:\n"
        QUERY
        "mov %rdi,%r9\n"
        "lea output(%rip),%rdi\n"
        "mov $700,%ecx\n"
        "mov $17,%eax\n"
        "rep stosb\n"
        "mov %r9,%rdi\n"
        "add $64,%rsi\n"
        QUERY
        "ret\n");

void repair(ucontext_t *ctx)
{
    greg_t *g = ctx->uc_mcontext.gregs;
    if (g[REG_RIP] != (greg_t)fault_pc)
        _exit(10);
    g[REG_RIP] = (greg_t)recovered;
}

static void fetch_charges(void)
{
    struct sigaction action = {.sa_sigaction = measure_fault, .sa_flags = SA_SIGINFO};
    sigemptyset(&action.sa_mask);
    unsigned char *p = mmap(NULL, 8192, PROT_READ | PROT_WRITE | PROT_EXEC,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED || sigaction(SIGSEGV, &action, NULL) || mprotect(p + 4096, 4096, PROT_NONE))
        _exit(11);
    p[4094] = 0x90;
    p[4095] = 0x0f;
    /* Denied first page, straddling first instruction, and a physical split
     * after NOP. Splitting the last block must not charge the fetch twice. */
    for (int offset = 4096; offset >= 4094; --offset) {
        struct stats before;
        fault_pc = p + (offset == 4096 ? 4096 : 4095);
        fault_region(SB_AMD64_STATS, &before, sizeof(before), p + offset);
        if (handler_stats.debits - before.debits != 3)
            _exit(12);
    }
    if (munmap(p, 8192))
        _exit(13);
}

int main(void)
{
    struct stats s[2] = {0};
    if (region(SB_AMD64_STATS, s, sizeof(*s)) || !s[0].debits ||
        s[1].debits - s[0].debits != 202) {
        fprintf(stderr, "unexpected debits %lu to %lu\n", s[0].debits, s[1].debits);
        return 1;
    }
    if (repeated(SB_AMD64_STATS, s, sizeof(*s)) || output[699] != 17 ||
        s[1].debits - s[0].debits != 3 || s[1].pieces - s[0].pieces != 3)
        return 2;
    fetch_charges();
    puts("DYNAMIC CHARGES 202");
    return 0;
}
