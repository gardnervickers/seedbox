/* flushbench THREADS ITERS MODE PARK — price of one application IC IVAU flush under DynamoRIO (measurement only).
 * seedbox-bench fixture, imported from the next-levers campaign's flushbench (skip-empty: 310 -> 0.34 us per
 * empty flush). Changes on import: window.h markers around the loop, and the work line seedbox-bench parses
 * (wall_ns, check). Peer readiness still yields 200 times after the parked count, as recorded; the design's
 * /proc/<tid>/syscall readiness is a stage-3 variant.
 * THREADS peers park in a blocking read; the main thread then invalidates one 64-byte line of a page of
 * generated code ITERS times and prints ns per iteration.
 *   MODE empty : the page's code ran once before the loop, never inside it (after the first flush the page
 *                has no fragments);
 *   MODE live  : the code is called before every invalidation (each flush deletes and rebuilds its block);
 *   MODE call  : the code is called every iteration, with no invalidation (baseline for live);
 *   MODE none  : an empty loop reading the clock only.
 * PARK read: peers block in read() on an empty pipe (a syscall DynamoRIO runs inside the code cache);
 * PARK futex: peers block in a futex wait (a syscall DynamoRIO's dispatcher makes for them). */
#define _GNU_SOURCE
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <linux/futex.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#include "window.h"

static int park[2];
static atomic_int parked;

static int park_futex;
static _Atomic unsigned int futex_word;

static void *peer(void *arg)
{
    char byte;
    (void)arg;
    atomic_fetch_add(&parked, 1);
    if (park_futex) {
        for (;;)
            syscall(SYS_futex, &futex_word, FUTEX_WAIT, 0, NULL, NULL, 0);
    }
    while (read(park[0], &byte, 1) < 0) {
    }
    return NULL;
}

static uint64_t now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000ull + (uint64_t)t.tv_nsec;
}

int main(int argc, char **argv)
{
    if (argc != 5)
        return 2;
    park_futex = strcmp(argv[4], "futex") == 0;
    int threads = atoi(argv[1]);
    long iters = atol(argv[2]);
    const char *mode = argv[3];
    if (pipe(park) != 0)
        return 3;
    for (int i = 0; i < threads; i++) {
        pthread_t t;
        if (pthread_create(&t, NULL, peer, NULL) != 0)
            return 4;
    }
    while (atomic_load(&parked) != threads)
        sched_yield();
    for (int i = 0; i < 200; i++)
        sched_yield(); /* let each peer reach its read */
    uint32_t *code = mmap(NULL, 4096, PROT_READ | PROT_WRITE | PROT_EXEC,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (code == MAP_FAILED)
        return 5;
    code[0] = 0xd2800540; /* mov x0, #42 */
    code[1] = 0xd65f03c0; /* ret */
    __builtin___clear_cache((char *)code, (char *)code + 8);
    long (*fn)(void) = (long (*)(void))code;
    long sum = fn();
    int live = strcmp(mode, "live") == 0, call = strcmp(mode, "call") == 0;
    int flush = live || strcmp(mode, "empty") == 0;
    bench_mark("bench.start");
    uint64_t start = now();
    for (long i = 0; i < iters; i++) {
        if (live || call)
            sum += fn();
        if (flush) {
            code[0] = 0xd2800540 | (uint32_t)(i & 1) << 5; /* the immediate alternates */
            __builtin___clear_cache((char *)code, (char *)code + 4);
        }
    }
    uint64_t end = now();
    bench_mark("bench.end");
    printf("park=%s threads=%d mode=%s iters=%ld ns_per_iter=%llu wall_ns=%llu check=%ld\n", argv[4], threads,
           mode, iters, (unsigned long long)((end - start) / (uint64_t)iters), (unsigned long long)(end - start),
           sum);
    fflush(stdout);
    _exit(0);
}
