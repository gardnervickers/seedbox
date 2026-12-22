/* Threads that write one file, so that each write contends for its inode lock.
 *
 * Ticks land in the charge at system call entry, so a writer whose time slice
 * has ended is switched out at the first rescheduling point after it: inside
 * the write, with the lock held. The other writers queue for the lock. One
 * that has waited more than a tick asks the holder to hand the lock over, and
 * sleeps. The holder's release then wakes it, but a SCHED_BATCH wakeup does
 * not preempt, so the holder comes back for the lock first. The lock is free
 * and promised to a task that cannot run until this one waits or the clock
 * moves.
 *
 * Linux spins there on a multiprocessor kernel, expecting the promised task to
 * run elsewhere. With one processor and a clock that the spin does not
 * advance, the guest hangs. */
#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#define SB_FIXTURE "WRITERS"
#include "guest_translator_support.h"

#define WRITERS 3
/* At 1 us a system call each writer alone spans several 10 ms ticks. */
#define WRITES 20000

static int file;
static volatile uint32_t start;

static void *writer(void *argument)
{
    static const char page[4096];
    long written = 0;
    futex_wait_while(&start, 0);
    for (int i = 0; i < WRITES; i++)
        written += pwrite(file, page, sizeof(page), 0) == sizeof(page);
    *(long *)argument = written;
    return NULL;
}

int main(void)
{
    struct sched_param priority = {0};
    pthread_t threads[WRITERS];
    long written[WRITERS] = {0};
    require((file = open("/shared", O_RDWR | O_CREAT | O_CLOEXEC, 0600)) >= 0);
    /* The threads inherit the policy. musl's own sched_setscheduler only
     * returns ENOSYS. */
    require(!syscall(SYS_sched_setscheduler, 0, SCHED_BATCH, &priority));
    for (int i = 0; i < WRITERS; i++)
        require(!pthread_create(&threads[i], NULL, writer, &written[i]));
    sb_begin();
    start = 1;
    futex_wake(&start);
    for (int i = 0; i < WRITERS; i++) {
        require(!pthread_join(threads[i], NULL));
        check("written", written[i] == WRITES);
    }
    return sb_end();
}
