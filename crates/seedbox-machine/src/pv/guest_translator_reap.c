/* A process reaped while its last thread is still freeing its /proc entries.
 *
 * The last thread of a process whose leader is already a zombie wakes the
 * parent, and then frees the directory cache's entries for its own
 * /proc/PID/task/TID. The parent, a real-time task, takes the processor at
 * the first rescheduling point after that, which is inside the freeing of one
 * entry. Its wait then frees /proc/PID and must wait for that entry to go.
 * Linux walks the directory tree until it has, and nothing in that walk
 * advances this guest's clock, so without a sleep there the guest hangs.
 *
 * It takes a file looked up under the thread's directory. glibc's
 * pthread_setname_np opens .../comm to name another thread, as CoreCLR does. */
#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <sys/mount.h>
#include <sys/stat.h>
#define SB_FIXTURE "REAP"
#include "guest_translator_support.h"

#ifndef SCHED_RESET_ON_FORK
#define SCHED_RESET_ON_FORK 0x40000000
#endif

#define ROUNDS 64

static volatile uint32_t thread_id, looked_up;

static void read_file(const char *path, char *text, size_t bytes)
{
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    ssize_t n;
    require(fd >= 0 && (n = read(fd, text, bytes - 1)) > 0 && !close(fd));
    text[n] = 0;
}

/* Outlives the leader, so that its own exit is what wakes the parent. */
static void *last(void *argument)
{
    char stat[512], *state;
    __atomic_store_n(&thread_id, (uint32_t)syscall(SYS_gettid), __ATOMIC_RELEASE);
    futex_wake(&thread_id);
    futex_wait_while(&looked_up, 0);
    for (;;) {
        read_file("/proc/self/stat", stat, sizeof(stat));
        require((state = strrchr(stat, ')')) && state[1] == ' ');
        if (state[2] == 'Z')
            break;
        sched_yield();
    }
    syscall(SYS_exit, 0);
    return argument;
}

static int leader(void)
{
    char path[64], name[32];
    pthread_t thread;
    require(!pthread_create(&thread, NULL, last, NULL));
    futex_wait_while(&thread_id, 0);
    snprintf(path, sizeof(path), "/proc/self/task/%u/comm", thread_id);
    read_file(path, name, sizeof(name));
    __atomic_store_n(&looked_up, 1, __ATOMIC_RELEASE);
    futex_wake(&looked_up);
    syscall(SYS_exit, 0);
    return 1;
}

int main(void)
{
    struct sched_param priority = {.sched_priority = 1};
    require(!mkdir("/proc", 0555) || errno == EEXIST);
    require(!mount("proc", "/proc", "proc", 0, NULL) || errno == EBUSY);
    /* musl's own sched_setscheduler only returns ENOSYS. */
    require(!syscall(SYS_sched_setscheduler, 0, SCHED_FIFO | SCHED_RESET_ON_FORK, &priority));
    sb_begin();
    for (int i = 0; i < ROUNDS; i++)
        check("reaped", in_child(leader) == 0);
    return sb_end();
}
