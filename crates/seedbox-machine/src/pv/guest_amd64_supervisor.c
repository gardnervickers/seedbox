/* Unmarked PID 1. Only the child enters the translator on a successful exec. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <sys/reboot.h>
#include <sys/wait.h>
#include <unistd.h>
#include "amd64.h"

int main(void)
{
    uint32_t settings[2];
    uint64_t stats[SB_AMD64_STATS_BYTES / 8];
    int status = -1;
    if (prctl(SB_AMD64_STATS, stats, sizeof(stats), 0UL, 0UL) != -1 || errno != EINVAL) {
        puts("DYNAMIC FAIL status=pid1");
        fflush(stdout);
        reboot(RB_POWER_OFF);
        return 1;
    }
    pid_t pid = fork();
    if (!pid) {
        int fd = open("/settings", O_RDONLY | O_CLOEXEC);
        if (fd < 0 || read(fd, settings, sizeof(settings)) != sizeof(settings))
            _exit(120);
        if (settings[0] && prctl(SB_ARM_AMD64, (unsigned long)settings[0],
                                (unsigned long)settings[1], 0UL, 0UL))
            _exit(121);
        execl("/app", "/app", (char *)NULL);
        _exit(122);
    }
    if (pid > 0 && waitpid(pid, &status, 0) == pid && !status)
        puts("DYNAMIC PASS");
    else
        printf("DYNAMIC FAIL status=%d\n", status);
    fflush(stdout);
    reboot(RB_POWER_OFF);
    return 1;
}
