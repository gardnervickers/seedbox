/* io_uring's kernel threads, wherever Linux lets one of them wait by looping.
 *
 * Linux polls a submission queue, and retries the cancellation of a request
 * that a worker is running, without sleeping. Another processor or the tick
 * ends those loops. This guest has one processor, and its clock does not move
 * while the kernel loops, so without a sleep there the guest hangs.
 *
 * A case gives its threads priorities that make the looping one run while the
 * thread it waits for holds something. A real-time task takes the processor at
 * the first rescheduling point after its wakeup, which places that point. */
#define _GNU_SOURCE
#include <linux/io_uring.h>
#include <pthread.h>
#include <sched.h>
#include <sys/mount.h>
#include <sys/resource.h>
#include <sys/stat.h>
#define SB_FIXTURE "URING"
#include "guest_translator_support.h"

#ifndef SCHED_RESET_ON_FORK
#define SCHED_RESET_ON_FORK 0x40000000
#endif

#define ROUNDS 8
#define ENTRIES 4

struct ring {
    int fd, held;
    size_t bytes;
    char *map;
    struct io_uring_sqe *entries;
    struct io_uring_params at;
};

static uint32_t *word(struct ring *ring, uint32_t offset)
{
    return (uint32_t *)(void *)(ring->map + offset);
}

/* A thread the kernel creates for this task inherits both. */
static void schedule_as(int policy, int nice)
{
    struct sched_param priority = {.sched_priority = policy == SCHED_FIFO};
    /* musl's own sched_setscheduler only returns ENOSYS. */
    require(!syscall(SYS_sched_setscheduler, 0, policy | SCHED_RESET_ON_FORK, &priority) &&
            (policy == SCHED_FIFO || !setpriority(PRIO_PROCESS, 0, nice)));
}

static int enter(struct ring *ring, unsigned submit, unsigned wait, unsigned flags)
{
    return (int)syscall(SYS_io_uring_enter, ring->fd, submit, wait, flags, NULL, 0);
}

static int control(struct ring *ring, unsigned operation, const void *argument, unsigned count)
{
    return (int)syscall(SYS_io_uring_register, ring->fd, operation, argument, count);
}

/* The ring alone holds the write end of a pipe, which closes with it. */
static struct ring create(unsigned flags)
{
    int ends[2];
    struct ring ring = {.at = {.flags = flags, .sq_thread_idle = 1}};
    ring.fd = (int)syscall(SYS_io_uring_setup, ENTRIES, &ring.at);
    require(ring.fd >= 0 && (ring.at.features & IORING_FEAT_SINGLE_MMAP));
    ring.bytes = ring.at.cq_off.cqes + ring.at.cq_entries * sizeof(struct io_uring_cqe);
    if (ring.bytes < ring.at.sq_off.array + ENTRIES * sizeof(uint32_t))
        ring.bytes = ring.at.sq_off.array + ENTRIES * sizeof(uint32_t);
    ring.map = mmap(NULL, ring.bytes, PROT_READ | PROT_WRITE, MAP_SHARED, ring.fd,
                    IORING_OFF_SQ_RING);
    ring.entries = mmap(NULL, ENTRIES * sizeof(struct io_uring_sqe), PROT_READ | PROT_WRITE,
                        MAP_SHARED, ring.fd, IORING_OFF_SQES);
    require(ring.map != MAP_FAILED && ring.entries != MAP_FAILED);
    require(!pipe2(ends, O_CLOEXEC) && !control(&ring, IORING_REGISTER_FILES, &ends[1], 1) &&
            !close(ends[1]));
    ring.held = ends[0];
    return ring;
}

/* Closes the ring and waits until the kernel has freed it. */
static int destroy(struct ring *ring)
{
    char byte;
    require(!munmap(ring->map, ring->bytes) &&
            !munmap(ring->entries, ENTRIES * sizeof(struct io_uring_sqe)) && !close(ring->fd));
    return read(ring->held, &byte, 1) == 0;
}

/* Adds one request, a byte for `fd` or nothing at all. */
static void publish(struct ring *ring, int fd, unsigned flags)
{
    uint32_t *tail = word(ring, ring->at.sq_off.tail), at = *tail % ENTRIES;
    struct io_uring_sqe *entry = &ring->entries[at];
    memset(entry, 0, sizeof(*entry));
    entry->opcode = fd < 0 ? IORING_OP_NOP : IORING_OP_WRITE;
    entry->flags = (uint8_t)flags;
    entry->fd = fd;
    entry->addr = (uintptr_t)"b";
    entry->len = fd < 0 ? 0 : 1;
    word(ring, ring->at.sq_off.array)[at] = at;
    __atomic_store_n(tail, *tail + 1, __ATOMIC_SEQ_CST);
}

/* The polling thread asks to be woken, as it does whenever it sleeps. */
static int asleep(struct ring *ring)
{
    return __atomic_load_n(word(ring, ring->at.sq_off.flags), __ATOMIC_SEQ_CST) &
           IORING_SQ_NEED_WAKEUP;
}

static void until_asleep(struct ring *ring)
{
    while (!asleep(ring))
        sched_yield();
}

/* Takes every completion there is and returns their number. */
static uint32_t completed(struct ring *ring)
{
    uint32_t *head = word(ring, ring->at.cq_off.head), first = *head;
    uint32_t tail = __atomic_load_n(word(ring, ring->at.cq_off.tail), __ATOMIC_ACQUIRE);
    __atomic_store_n(head, tail, __ATOMIC_RELEASE);
    return tail - first;
}

static int polled(void)
{
    struct ring ring = create(IORING_SETUP_SQPOLL);
    for (int i = 0; i < 4; i++) {
        until_asleep(&ring);
        publish(&ring, -1, 0);
        require(enter(&ring, 1, 1, IORING_ENTER_GETEVENTS |
                      (asleep(&ring) ? IORING_ENTER_SQ_WAKEUP : 0)) == 1);
        require(completed(&ring) == 1);
    }
    return !destroy(&ring);
}

/* The polling thread first runs with a request it may not submit yet. */
static int disabled(void)
{
    schedule_as(SCHED_FIFO, 0);
    struct ring ring = create(IORING_SETUP_SQPOLL | IORING_SETUP_R_DISABLED);
    publish(&ring, -1, 0);
    schedule_as(SCHED_OTHER, 0);
    /* Linux polls until the ring is enabled, so there is nothing to wait for. */
    for (int i = 0; i < 4; i++)
        sched_yield();
    require(!completed(&ring) && !control(&ring, IORING_REGISTER_ENABLE_RINGS, NULL, 0));
    require(!enter(&ring, 0, 1, IORING_ENTER_GETEVENTS) && completed(&ring) == 1);
    return !destroy(&ring);
}

/* The polling thread wakes to a request on a ring that is already closed, and
 * is preferred to the worker that has to finish closing it. */
static int closed(void)
{
    schedule_as(SCHED_OTHER, -20);
    struct ring ring = create(IORING_SETUP_SQPOLL);
    until_asleep(&ring);
    schedule_as(SCHED_FIFO, 0);
    publish(&ring, -1, 0);
    require(enter(&ring, 1, 0, IORING_ENTER_SQ_WAKEUP) == 1);
    return !destroy(&ring);
}

static volatile uint32_t attach, attached;

/* Shares the polling thread of the ring it is given with a ring of its own. It
 * is preferred to that thread, but its wakeup does not preempt it. */
static void *attacher(void *argument)
{
    struct ring *ring = argument;
    struct io_uring_params at = {.flags = IORING_SETUP_SQPOLL | IORING_SETUP_ATTACH_WQ,
                                 .wq_fd = (uint32_t)ring->fd};
    schedule_as(SCHED_OTHER, -20);
    __atomic_store_n(&attached, 1, __ATOMIC_RELEASE);
    futex_wake(&attached);
    futex_wait_while(&attach, 0);
    int fd = (int)syscall(SYS_io_uring_setup, ENTRIES, &at);
    require(fd >= 0 && !close(fd));
    return NULL;
}

/* The polling thread loses the processor while it completes a request, holding
 * the lock that the attaching thread then waits for. */
static int parked(void)
{
    char page[4096] = {0};
    int full[2];
    pthread_t thread;
    struct ring ring = create(IORING_SETUP_SQPOLL);
    require(!pipe2(full, O_CLOEXEC) && fcntl(full[1], F_SETPIPE_SZ, sizeof(page)) > 0 &&
            write(full[1], page, sizeof(page)) == sizeof(page));
    require(!pthread_create(&thread, NULL, attacher, &ring));
    futex_wait_while(&attached, 0);
    until_asleep(&ring);
    publish(&ring, full[1], 0);
    require(enter(&ring, 1, 0, IORING_ENTER_SQ_WAKEUP) == 1);
    /* A sleeping thread has taken the request and waits for room. */
    while (*word(&ring, ring.at.sq_off.head) != 1 || !asleep(&ring))
        sched_yield();
    schedule_as(SCHED_FIFO, 0);
    require(read(full[0], page, sizeof(page)) == sizeof(page) && read(full[0], page, 1) == 1);
    __atomic_store_n(&attach, 1, __ATOMIC_RELEASE);
    futex_wake(&attach);
    require(!pthread_join(thread, NULL));
    return !destroy(&ring);
}

/* Returns while the ring's one worker holds a second request that it has not
 * finished, and is not preferred to anything. */
static struct ring interrupted(unsigned flags)
{
    char byte;
    int woken[2];
    unsigned workers[2] = {1, 1};
    schedule_as(SCHED_BATCH, 19);
    struct ring ring = create(flags);
    require(!pipe2(woken, O_CLOEXEC) &&
            !control(&ring, IORING_REGISTER_IOWQ_MAX_WORKERS, workers, 2));
    if (flags & IORING_SETUP_SQPOLL)
        until_asleep(&ring);
    publish(&ring, woken[1], IOSQE_ASYNC);
    publish(&ring, woken[1], IOSQE_ASYNC);
    require(enter(&ring, 2, 0, IORING_ENTER_SQ_WAKEUP) == 2);
    schedule_as(SCHED_FIFO, 0);
    require(read(woken[0], &byte, 1) == 1);
    return ring;
}

static int closed_while_running(void)
{
    struct ring ring = interrupted(0);
    return !destroy(&ring);
}

/* The polling thread cancels its requests itself when the process exits. It is
 * preferred to its worker here. */
static int exited_while_running(void)
{
    struct ring ring = interrupted(IORING_SETUP_SQPOLL);
    struct sched_param priority = {.sched_priority = 1};
    char path[64], text[1024], *line;
    snprintf(path, sizeof(path), "/proc/self/fdinfo/%d", ring.fd);
    int fd = open(path, O_RDONLY | O_CLOEXEC), thread;
    ssize_t bytes = read(fd, text, sizeof(text) - 1);
    require(bytes > 0);
    text[bytes] = 0;
    require((line = strstr(text, "SqThread:")) && sscanf(line, "SqThread: %d", &thread) == 1 &&
            thread > 0 && !syscall(SYS_sched_setscheduler, thread, SCHED_FIFO, &priority));
    return 0;
}

static int rounds(int (*body)(void))
{
    int good = 0;
    for (int i = 0; i < ROUNDS; i++)
        good += !in_child(body);
    return good == ROUNDS;
}

int main(void)
{
    require(!mkdir("/proc", 0555) || errno == EEXIST);
    require(!mount("proc", "/proc", "proc", 0, NULL) || errno == EBUSY);
    sb_begin();
    check("a polling thread submits, sleeps and wakes", rounds(polled));
    check("a disabled ring's request waits for the ring", rounds(disabled));
    check("a request on a closed ring is dropped", rounds(closed));
    check("a polling thread lets go of its lock", rounds(parked));
    check("closing a ring outlives a running request", rounds(closed_while_running));
    check("an exit outlives a polled ring's running request", rounds(exited_while_running));
    return sb_end();
}
