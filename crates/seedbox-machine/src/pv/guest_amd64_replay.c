/* Keep the architectural result and both entropy streams observable across
 * a mid-loop checkpoint. CPUID deliberately does not advertise either draw. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <unistd.h>
#include "guest_amd64_stats.h"

/* A taken link back to the ADD costs exactly one debit. Include the
 * fallthrough block that takes the final sample, for 4097 debits in all. */
extern long measured_loop(int, struct stats *, unsigned long);
__asm__(".text\n"
        "measured_loop: " QUERY
        "xor %r9d,%r9d\n"
        "mov $4096,%r8d\n"
        "1: add %r8,%r9\n"
        "dec %r8\n"
        "jnz 1b\n"
        "add %rdx,%rsi\n"
        QUERY
        "mov %r9,%rax\n"
        "ret\n");

static uint64_t draw(void)
{
    uint64_t word, flags;
    __asm__ volatile("rdseed %0\npushfq\npop %1"
                     : "=r"(word), "=r"(flags) :: "cc");
    if ((flags & 0x8d5) != 1)
        _exit(10);
    return word;
}

int main(void)
{
    uint64_t a = UINT64_MAX, b = UINT64_MAX, flags, c, child;
    struct stats samples[2] = {0}, final;
    int pipefd[2], status;
    uint32_t period;
    int fd = open("/settings", O_RDONLY | O_CLOEXEC);
    if (fd < 0 || read(fd, &period, sizeof(period)) != sizeof(period) || !period || close(fd))
        return 8;
    setbuf(stdout, NULL);
    __asm__ volatile("std\nrdrand %w0\npushfq\npop %1\ncld"
                     : "+r"(a), "=r"(flags) :: "cc");
    if ((flags & 0xcd5) != 0x401 || (a >> 16) != (UINT64_MAX >> 16))
        return 1;
    puts("DYNAMIC READY");
    if (measured_loop(SB_AMD64_STATS, samples, sizeof(*samples)) != 8390656 ||
        !samples[0].debits || samples[1].debits - samples[0].debits != 4097 ||
        samples[1].charges - samples[0].charges != (samples[0].debits % period + 4097) / period ||
        samples[1].links <= samples[0].links)
        return 2;
    __asm__ volatile("rdrand %k0\npushfq\npop %1"
                     : "+r"(b), "=r"(flags) :: "cc");
    if ((flags & 0x8d5) != 1 || b >> 32)
        return 3;
    puts("DYNAMIC HOT");
    if (pipe(pipefd))
        return 4;
    pid_t pid = fork();
    if (!pid) {
        uint64_t sample = draw();
        _exit(write(pipefd[1], &sample, sizeof(sample)) == sizeof(sample) ? 0 : 5);
    }
    close(pipefd[1]);
    c = draw();
    if (pid < 0 || read(pipefd[0], &child, sizeof(child)) != sizeof(child) ||
        waitpid(pid, &status, 0) != pid || status || c == child)
        return 6;
    if (prctl(SB_AMD64_STATS, &final, sizeof(final), 0UL, 0UL) ||
        final.draws != 3 || final.charges != final.debits / period)
        return 7;
    printf("DYNAMIC ENTROPY %lx %lx %lx %lx\n", a, b, c, child);
    return 0;
}
