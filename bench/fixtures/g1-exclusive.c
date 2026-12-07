/* seedbox-bench guard G1 (DESIGN section 9), the cpu-loop --exclusive fixture of
 * fix/budget1-exclusive-livelock with its own main. `seedbox-bench guard g1` runs it
 * at budgets 1, 97 and 10,000 and expects EXCLUSIVE=OK COUNT=2000.
 *
 * Public PV exclusive-reservation contract: a progress checkpoint between an
 * application's load-exclusive and its store-exclusive keeps the reservation
 * when nothing else ran on the guest CPU meanwhile.
 *
 * Each increment has musl's a_cas shape: a load-exclusive, then a compare and
 * conditional branch that ends the block, then the store-exclusive in the next
 * block. At a budget of one block every block entry checkpoints, so a
 * checkpoint comes between every load and its store; one that cleared the
 * reservation would fail every store, and the loop would never finish. The main
 * thread counts first, then a second thread counts while the main thread waits
 * in pthread_join: musl takes its own internal locks with the same shape once
 * a process has threads.
 *
 * Completion is the positive signal: a lost reservation retries forever and
 * the test's simulated deadline fails it. No pacing is involved. x86-64 has no
 * exclusives; it runs the same counts with a compare-and-swap. */
#define _GNU_SOURCE
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>

enum { INCREMENTS = 1000 };

static uint32_t counter;

static int compare_and_swap(uint32_t *address, uint32_t expected, uint32_t desired) {
#if defined(__aarch64__)
    uint32_t old, failed;
    __asm__ volatile("1: ldaxr %w0, [%2]\n"
                     "   cmp %w0, %w3\n"
                     "   b.ne 2f\n"
                     "   stlxr %w1, %w4, [%2]\n"
                     "   cbnz %w1, 1b\n"
                     "2:"
                     : "=&r"(old), "=&r"(failed)
                     : "r"(address), "r"(expected), "r"(desired)
                     : "memory", "cc");
    return old == expected;
#elif defined(__x86_64__)
    return __atomic_compare_exchange_n(address, &expected, desired, 0, __ATOMIC_SEQ_CST,
                                       __ATOMIC_SEQ_CST);
#else
#error This fixture covers ARM64 or x86-64 PV instrumentation only
#endif
}

static void *count(void *unused) {
    (void)unused;
    for (int i = 0; i < INCREMENTS; i++) {
        uint32_t seen;
        do
            seen = __atomic_load_n(&counter, __ATOMIC_RELAXED);
        while (!compare_and_swap(&counter, seen, seen + 1));
    }
    return NULL;
}

int main(void) {
    count(NULL);
    pthread_t thread;
    if (pthread_create(&thread, NULL, count, NULL) || pthread_join(thread, NULL)) return 84;
    printf("EXCLUSIVE=OK COUNT=%u\n", __atomic_load_n(&counter, __ATOMIC_RELAXED));
    return 0;
}
