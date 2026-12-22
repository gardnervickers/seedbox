/* Native acceptance subject: kernel OOM kills versus an ordinary SIGKILL. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* Dirty one more retained anonymous mebibyte, page by page. */
static int dirty(void) {
    volatile unsigned char *memory = mmap(NULL, 1 << 20, PROT_READ | PROT_WRITE,
                                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (memory == MAP_FAILED) return 0;
    for (unsigned i = 0; i < (1 << 20); i += 4096) memory[i] = 1;
    return 1;
}

/* The preferred victim: holds memory, says so, and never allocates again. As
 * a batch task its wakeup does not preempt, so once killed it runs only when
 * the allocator's time slice ends. */
static int hold(int ready) {
    struct sched_param parameters = { 0 };
    /* musl's own sched_setscheduler only returns ENOSYS. */
    if (syscall(SYS_sched_setscheduler, 0, SCHED_BATCH, &parameters)) return 77;
    int adjust = open("/proc/self/oom_score_adj", O_WRONLY);
    if (adjust < 0 || write(adjust, "1000", 4) != 4) return 71;
    for (int i = 0; i < 24; ++i) if (!dirty()) return 70;
    if (write(ready, "r", 1) != 1) return 72;
    for (;;) pause();
}

/* The kernel kills the idle child for this process's allocation, which must
 * then wait for the child to exit and succeed. */
static int other(void) {
    int ready[2], status;
    char byte;
    if (pipe(ready)) return 73;
    pid_t child = fork(), exited;
    if (child < 0) return 74;
    if (!child) _exit(hold(ready[1]));
    close(ready[1]);
    if (read(ready[0], &byte, 1) != 1) return 75;
    printf("victim pid=%d\n", child);
    fflush(stdout);
    while (!(exited = waitpid(child, &status, WNOHANG))) if (!dirty()) return 70;
    if (exited != child || !WIFSIGNALED(status) || WTERMSIG(status) != SIGKILL) return 76;
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 2 || prctl(PR_SET_NAME, "oom-fixture")) return 64;
    if (!strcmp(argv[1], "oom-other")) return other();
    printf("victim pid=%d\n", getpid());
    fflush(stdout);
    if (!strcmp(argv[1], "sigkill")) {
        kill(getpid(), SIGKILL);
        return 65;
    }
    if (strcmp(argv[1], "oom")) return 64;
    /* The supported guest kernel must kill the allocating process; ENOMEM is
     * a failed oracle. */
    while (dirty());
    return 70;
}
