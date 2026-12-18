/* Keep the architectural result and both entropy streams observable across
 * a mid-loop checkpoint. CPUID deliberately does not advertise either draw. */
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <unistd.h>
#include "amd64.h"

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
    uint64_t stats[SB_AMD64_STATS_BYTES / 8];
    int pipefd[2], status;
    setbuf(stdout, NULL);
    __asm__ volatile("std\nrdrand %w0\npushfq\npop %1\ncld"
                     : "+r"(a), "=r"(flags) :: "cc");
    if ((flags & 0xcd5) != 0x401 || (a >> 16) != (UINT64_MAX >> 16))
        return 1;
    puts("DYNAMIC READY");
    uint64_t count = 4096, sum = 0;
    __asm__ volatile("1: add %1,%0\ndec %1\njnz 1b"
                     : "+&r"(sum), "+r"(count) :: "cc");
    if (sum != 8390656)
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
    if (prctl(SB_AMD64_STATS, stats, sizeof(stats), 0UL, 0UL) ||
        stats[5] != 3 || stats[0] != stats[7] || !stats[3])
        return 7;
    printf("DYNAMIC ENTROPY %lx %lx %lx %lx\n", a, b, c, child);
    return 0;
}
