/* Lock-free algorithms whose correctness depends on the AArch64 exclusive
 * reservation, under the translated guest.
 *
 * The translator emulates LDXR/STXR: a host interruption would clear the
 * physical monitor at a point the guest cannot reproduce, so it retains the
 * address, shape, value and an epoch and commits under a fresh native pair.
 * An emulation that compared the retained value alone would answer a
 * scheduled A->B->A wrongly, and every algorithm here is built on exclusive
 * pairs in inline assembly rather than on compiler builtins, which would
 * select the LSE atomics and test nothing of the kind.
 *
<<<<<<< HEAD
 * The scenarios: exclusive fetch-add at 8, 16, 32 and 64 bits and on both
 * pair widths, a spinlock guarding a plain counter and a log, a Treiber
 * stack whose nodes must stay conserved, and the scheduled A->B->A whose
 * store-exclusive must fail.
||||||| 5b21c59f6
 * Scenarios ported from the DynamoRIO fork's
 * seedbox-tests/dynamorio/translator/exclusive.c, itself derived from DR
 * 356c1821's suite/tests/client-interface/a64_prop_exclusive.c
 * (BSD-3-Clause, Copyright (c) 2026 Google, Inc.). This is a reduced,
 * independently written fixture and shares no source with either: exclusive
 * fetch-add at 8, 16, 32 and 64 bits and on both pair widths, a spinlock
 * guarding a plain counter and a log, a Treiber stack whose nodes must stay
 * conserved, and the scheduled A->B->A whose store-exclusive must fail.
=======
 * The cases are exclusive fetch-add at 8, 16, 32 and 64 bits and on both pair
 * widths, a spinlock guarding a plain counter and a log, a Treiber stack whose
 * nodes must stay conserved, and the scheduled A->B->A whose store-exclusive
 * must fail.
>>>>>>> origin/fix/drop-test-headers
 *
 * Every expected value is recomputed serially once the threads have joined,
 * so no verdict depends on an interleaving. The handshakes are positive --
 * each side waits for the other's flag and yields the one guest CPU -- and
 * nothing sleeps or reads a clock. A wrong value, or a store-exclusive that
 * succeeds where another observer wrote the location, names its case on
 * stderr and exits nonzero. */
#include <pthread.h>
#include <sched.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define WORKERS 3u
#define ADD_OPS 192u
#define BYTE_OPS 64u /* 3 * 64 old values stay inside a byte */
#define PAIR_OPS 96u
#define PAIR_GAP 7u /* the two halves start this far apart */
#define LOCK_OPS 96u
#define STACK_OPS 96u
#define STACK_NODES 8u
#define ABA_ATTEMPTS 32u
#define CANARY 0x5a
#define CANARY64 0x5a5a5a5a5a5a5a5aULL
#define ABA_FIRST 0xaaaau
#define ABA_OTHER 0xb0b0b0b0u
#define ABA_STORED 0xbbbbu

__attribute__((noreturn, format(printf, 1, 2))) static void fail(const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    fputs("exclusive algorithms: ", stderr);
    vfprintf(stderr, format, arguments);
    va_end(arguments);
    fputc('\n', stderr);
    exit(1);
}

/* One exclusive pair per operation, with the arithmetic the only thing
 * between the load and the store. */
#define EXCLUSIVE_ADD(name, type, reg, load, store)                            \
    static type name(volatile type *target, type increment)                    \
    {                                                                          \
        type old, next;                                                        \
        uint32_t status;                                                       \
        __asm__ volatile("1:\n\t" load " %" reg "0, [%3]\n\t"                  \
                         "add %" reg "1, %" reg "0, %" reg "4\n\t" store       \
                         " %w2, %" reg "1, [%3]\n\t"                           \
                         "cbnz %w2, 1b"                                        \
                         : "=&r"(old), "=&r"(next), "=&r"(status)              \
                         : "r"(target), "r"(increment)                         \
                         : "memory");                                          \
        return old;                                                            \
    }

#define EXCLUSIVE_PAIR_ADD(name, type, reg, load, store)                       \
    static void name(volatile type *target, type increment, type *low,         \
                     type *high)                                               \
    {                                                                          \
        type old_low, old_high, next_low, next_high;                           \
        uint32_t status;                                                       \
        __asm__ volatile("1:\n\t" load " %" reg "0, %" reg "1, [%5]\n\t"       \
                         "add %" reg "2, %" reg "0, %" reg "6\n\t"             \
                         "add %" reg "3, %" reg "1, %" reg "6\n\t" store       \
                         " %w4, %" reg "2, %" reg "3, [%5]\n\t"                \
                         "cbnz %w4, 1b"                                        \
                         : "=&r"(old_low), "=&r"(old_high), "=&r"(next_low),   \
                           "=&r"(next_high), "=&r"(status)                     \
                         : "r"(target), "r"(increment)                         \
                         : "memory");                                          \
        *low = old_low;                                                        \
        *high = old_high;                                                      \
    }

EXCLUSIVE_ADD(add_byte, uint8_t, "w", "ldxrb", "stxrb")
EXCLUSIVE_ADD(add_half, uint16_t, "w", "ldaxrh", "stlxrh")
EXCLUSIVE_ADD(add_word, uint32_t, "w", "ldxr", "stxr")
EXCLUSIVE_ADD(add_long, uint64_t, "x", "ldaxr", "stlxr")
EXCLUSIVE_PAIR_ADD(add_pair32, uint32_t, "w", "ldxp", "stxp")
EXCLUSIVE_PAIR_ADD(add_pair64, uint64_t, "x", "ldaxp", "stlxp")

static uint32_t reserve_word(const volatile uint32_t *target)
{
    uint32_t value;
    __asm__ volatile("ldaxr %w0, [%1]" : "=r"(value) : "r"(target) : "memory");
    return value;
}

static uint32_t commit_word(volatile uint32_t *target, uint32_t value)
{
    uint32_t status;
    __asm__ volatile("stlxr %w0, %w2, [%1]"
                     : "=&r"(status)
                     : "r"(target), "r"(value)
                     : "memory");
    return status;
}

static void discard_reservation(void)
{
    __asm__ volatile("clrex" ::: "memory");
}

static uint32_t load_acquire(const volatile uint32_t *target)
{
    uint32_t value;
    __asm__ volatile("ldar %w0, [%1]" : "=r"(value) : "r"(target) : "memory");
    return value;
}

static void store_release(volatile uint32_t *target, uint32_t value)
{
    __asm__ volatile("stlr %w1, [%0]" : : "r"(target), "r"(value) : "memory");
}

static void store_plain(volatile uint32_t *target, uint32_t value)
{
    __asm__ volatile("str %w1, [%0]" : : "r"(target), "r"(value) : "memory");
}

static void run_workers(void *(*body)(void *))
{
    pthread_t workers[WORKERS];
    for (unsigned id = 0; id < WORKERS; ++id)
        if (pthread_create(&workers[id], NULL, body, (void *)(uintptr_t)id) != 0)
            fail("pthread_create failed");
    for (unsigned id = 0; id < WORKERS; ++id)
        pthread_join(workers[id], NULL);
}

/***************************************************************************
 * Exclusive fetch-add at every width, with canaries around each target.
 */
enum { CASE_BYTE, CASE_HALF, CASE_WORD, CASE_LONG, CASE_PAIR32, CASE_PAIR64, CASES };

static const char *const case_names[CASES] = {"byte",   "halfword", "word",
                                              "long",   "pair32",   "pair64"};
static const unsigned case_ops[CASES] = {BYTE_OPS, ADD_OPS,  ADD_OPS,
                                         ADD_OPS,  PAIR_OPS, PAIR_OPS};
static uint64_t old_values[CASES][WORKERS][ADD_OPS];

/* Each cell keeps its target's neighbours in the same doubleword, so a store
 * wider than its access shows up as a changed canary. */
static union cell {
    uint64_t whole;
    uint8_t bytes[8];
    uint16_t halves[4];
    uint32_t words[2];
} byte_cell, half_cell, word_cell, long_cell;

static _Alignas(16) uint32_t pair32[2];
static uint64_t pair32_guard;
static _Alignas(16) uint64_t pair64[2];
static uint64_t pair64_guard;

static void *counter_worker(void *argument)
{
    unsigned id = (unsigned)(uintptr_t)argument;
    for (unsigned op = 0; op < BYTE_OPS; ++op)
        old_values[CASE_BYTE][id][op] = add_byte(&byte_cell.bytes[3], 1);
    for (unsigned op = 0; op < ADD_OPS; ++op) {
        old_values[CASE_HALF][id][op] = add_half(&half_cell.halves[1], 1);
        old_values[CASE_WORD][id][op] = add_word(&word_cell.words[1], 1);
        old_values[CASE_LONG][id][op] = add_long(&long_cell.whole, 1);
        /* Interleave on the single guest CPU without waiting on anything. */
        if (op % 32 == 31)
            sched_yield();
    }
    for (unsigned op = 0; op < PAIR_OPS; ++op) {
        uint32_t low32, high32;
        add_pair32(pair32, 1, &low32, &high32);
        if (high32 != low32 + PAIR_GAP)
            fail("pair32: halves %u and %u moved apart", low32, high32);
        old_values[CASE_PAIR32][id][op] = low32;
        uint64_t low64, high64;
        add_pair64(pair64, 1, &low64, &high64);
        if (high64 != low64 + PAIR_GAP)
            fail("pair64: halves %llu and %llu moved apart",
                 (unsigned long long)low64, (unsigned long long)high64);
        old_values[CASE_PAIR64][id][op] = low64;
    }
    return NULL;
}

/* The old values a fetch-add returns are exactly 0..total-1, once each,
 * whatever order the threads ran in. */
static void check_history(unsigned which)
{
    static unsigned char seen[WORKERS * ADD_OPS];
    unsigned total = case_ops[which] * WORKERS;
    memset(seen, 0, total);
    for (unsigned id = 0; id < WORKERS; ++id)
        for (unsigned op = 0; op < case_ops[which]; ++op) {
            uint64_t value = old_values[which][id][op];
            if (value >= total)
                fail("%s: old value %llu is outside 0..%u", case_names[which],
                     (unsigned long long)value, total - 1);
            if (seen[value])
                fail("%s: old value %llu was returned twice", case_names[which],
                     (unsigned long long)value);
            seen[value] = 1;
        }
}

static void check_cell(const char *name, const union cell *cell, unsigned width,
                       unsigned index, uint64_t expected)
{
    for (unsigned byte = 0; byte < 8; ++byte) {
        bool inside = byte / width == index;
        uint64_t value = (cell->whole >> (byte * 8)) & 0xff;
        if (!inside && value != CANARY)
            fail("%s: neighbour byte %u is 0x%02llx, not the canary", name, byte,
                 (unsigned long long)value);
    }
    uint64_t found = width == 1   ? cell->bytes[index]
                     : width == 2 ? cell->halves[index]
                     : width == 4 ? cell->words[index]
                                  : cell->whole;
    if (found != expected)
        fail("%s: target is %llu, not %llu", name, (unsigned long long)found,
             (unsigned long long)expected);
}

static void counters_case(void)
{
    byte_cell.whole = half_cell.whole = word_cell.whole = CANARY64;
    byte_cell.bytes[3] = 0;
    half_cell.halves[1] = 0;
    word_cell.words[1] = 0;
    long_cell.whole = 0;
    pair32[0] = 0;
    pair32[1] = PAIR_GAP;
    pair64[0] = 0;
    pair64[1] = PAIR_GAP;
    pair32_guard = pair64_guard = CANARY64;

    run_workers(counter_worker);

    for (unsigned which = 0; which < CASES; ++which)
        check_history(which);
    check_cell("byte", &byte_cell, 1, 3, BYTE_OPS * WORKERS);
    check_cell("halfword", &half_cell, 2, 1, ADD_OPS * WORKERS);
    check_cell("word", &word_cell, 4, 1, ADD_OPS * WORKERS);
    if (long_cell.whole != ADD_OPS * WORKERS)
        fail("long: target is %llu", (unsigned long long)long_cell.whole);
    if (pair32[0] != PAIR_OPS * WORKERS || pair32[1] != PAIR_OPS * WORKERS + PAIR_GAP)
        fail("pair32: halves ended at %u and %u", pair32[0], pair32[1]);
    if (pair64[0] != PAIR_OPS * WORKERS || pair64[1] != PAIR_OPS * WORKERS + PAIR_GAP)
        fail("pair64: halves ended at %llu and %llu",
             (unsigned long long)pair64[0], (unsigned long long)pair64[1]);
    if (pair32_guard != CANARY64 || pair64_guard != CANARY64)
        fail("pair guard words moved");
}

/***************************************************************************
 * A spinlock built on an exclusive pair, guarding a plain counter and a log.
 */
static uint32_t lock_word;
static unsigned lock_counter;
static uint32_t lock_log[WORKERS * LOCK_OPS + 4];

static void lock_acquire(volatile uint32_t *lock)
{
    for (;;) {
        if (reserve_word(lock) == 0 && commit_word(lock, 1) == 0)
            return;
        /* Either the lock was held, which leaves the reservation live, or the
         * store failed, which already cleared it. */
        discard_reservation();
        sched_yield();
    }
}

static void lock_release(volatile uint32_t *lock)
{
    store_release(lock, 0);
}

static void *lock_worker(void *argument)
{
    unsigned id = (unsigned)(uintptr_t)argument;
    for (unsigned op = 0; op < LOCK_OPS; ++op) {
        lock_acquire(&lock_word);
        /* Plain accesses: only the reservation makes them exclusive. */
        unsigned slot = lock_counter++;
        if (slot < WORKERS * LOCK_OPS)
            lock_log[slot] = id * LOCK_OPS + op + 1;
        lock_release(&lock_word);
    }
    return NULL;
}

static void lock_case(void)
{
    static unsigned char logged[WORKERS * LOCK_OPS + 1];
    unsigned total = WORKERS * LOCK_OPS;
    lock_word = 0;
    lock_counter = 0;
    memset(lock_log, 0, sizeof lock_log);
    for (unsigned extra = 0; extra < 4; ++extra)
        lock_log[total + extra] = 0xdeadbeef;

    run_workers(lock_worker);

    if (lock_counter != total)
        fail("spinlock: the guarded counter reached %u, not %u", lock_counter, total);
    if (lock_word != 0)
        fail("spinlock: the lock was left held");
    memset(logged, 0, sizeof logged);
    for (unsigned slot = 0; slot < total; ++slot) {
        uint32_t id = lock_log[slot];
        if (id == 0 || id > total)
            fail("spinlock: log slot %u holds %u", slot, id);
        if (logged[id])
            fail("spinlock: operation %u was logged twice", id);
        logged[id] = 1;
    }
    for (unsigned extra = 0; extra < 4; ++extra)
        if (lock_log[total + extra] != 0xdeadbeef)
            fail("spinlock: the log ran past its end");
}

/***************************************************************************
 * A Treiber stack. Nothing is read or written between the load-exclusive and
 * the store-exclusive, so only the reservation stands between a concurrent
 * A->B->A on the head and a lost or duplicated node.
 */
static struct node {
    uint32_t next;
    uint32_t visits;
} nodes[STACK_NODES + 1];
static uint32_t stack_head;
static uint32_t head_guard;

static uint32_t stack_pop(void)
{
    for (;;) {
        uint32_t head = *(const volatile uint32_t *)&stack_head;
        if (head == 0)
            return 0;
        if (head > STACK_NODES)
            fail("stack: the head holds %u", head);
        uint32_t next = nodes[head].next;
        if (reserve_word(&stack_head) != head) {
            discard_reservation();
            sched_yield();
            continue;
        }
        if (commit_word(&stack_head, next) == 0)
            return head;
        sched_yield();
    }
}

static void stack_push(uint32_t index)
{
    for (;;) {
        uint32_t head = *(const volatile uint32_t *)&stack_head;
        nodes[index].next = head;
        if (reserve_word(&stack_head) != head) {
            discard_reservation();
            sched_yield();
            continue;
        }
        if (commit_word(&stack_head, index) == 0)
            return;
        sched_yield();
    }
}

static void *stack_worker(void *argument)
{
    (void)argument;
    for (unsigned op = 0; op < STACK_OPS; ++op) {
        uint32_t index;
        while ((index = stack_pop()) == 0)
            sched_yield();
        /* A popped node belongs to this thread alone; a duplicate here is a
         * lost reservation. */
        nodes[index].visits++;
        stack_push(index);
    }
    return NULL;
}

static void stack_case(void)
{
    static unsigned char seen[STACK_NODES + 1];
    memset(nodes, 0, sizeof nodes);
    stack_head = 0;
    head_guard = 0xfeedface;
    for (uint32_t index = 1; index <= STACK_NODES; ++index)
        stack_push(index);

    run_workers(stack_worker);

    memset(seen, 0, sizeof seen);
    unsigned depth = 0;
    for (uint32_t index = stack_head; index != 0; index = nodes[index].next) {
        if (index > STACK_NODES)
            fail("stack: node %u is outside the arena", index);
        if (seen[index])
            fail("stack: node %u appears twice in the chain", index);
        seen[index] = 1;
        ++depth;
    }
    if (depth != STACK_NODES)
        fail("stack: %u of %u nodes are reachable", depth, STACK_NODES);
    unsigned visits = 0;
    for (uint32_t index = 1; index <= STACK_NODES; ++index)
        visits += nodes[index].visits;
    if (visits != WORKERS * STACK_OPS)
        fail("stack: %u nodes were held, not %u", visits, WORKERS * STACK_OPS);
    if (head_guard != 0xfeedface)
        fail("stack: the word beside the head moved");
}

/***************************************************************************
 * The scheduled A->B->A. A load-exclusives the word and hands it to B, which
 * writes another value and the original back; A's store-exclusive must fail,
 * because another observer wrote the location. A store that succeeds is
 * exactly what an emulation comparing the retained value alone would answer.
 */
static _Alignas(4096) uint32_t aba_page[1024];
static _Alignas(4096) uint32_t flag_page[1024];
#define ABA_WORD (&aba_page[0])
#define FLAG_A (&flag_page[0])
#define FLAG_B (&flag_page[512])

static void *aba_writer(void *argument)
{
    (void)argument;
    for (uint32_t round = 1; round <= ABA_ATTEMPTS; ++round) {
        while (load_acquire(FLAG_A) != round)
            sched_yield();
        store_release(ABA_WORD, ABA_OTHER);
        store_release(ABA_WORD, ABA_FIRST);
        store_release(FLAG_B, round);
    }
    return NULL;
}

static void aba_case(void)
{
    pthread_t writer;
    store_plain(FLAG_A, 0);
    store_plain(FLAG_B, 0);
    if (pthread_create(&writer, NULL, aba_writer, NULL) != 0)
        fail("pthread_create failed");
    for (uint32_t round = 1; round <= ABA_ATTEMPTS; ++round) {
        store_plain(ABA_WORD, ABA_FIRST);
        uint32_t loaded = reserve_word(ABA_WORD);
        if (loaded != ABA_FIRST)
            fail("A->B->A round %u: loaded 0x%x", round, loaded);
        /* Hand the round to B and wait for its acknowledgement. */
        store_release(FLAG_A, round);
        while (load_acquire(FLAG_B) != round)
            sched_yield();
        uint32_t status = commit_word(ABA_WORD, ABA_STORED);
        uint32_t word = *(const volatile uint32_t *)ABA_WORD;
        if (status == 0)
            fail("A->B->A round %u: the store-exclusive succeeded after another "
                 "thread wrote the location, leaving 0x%x",
                 round, word);
        if (status != 1)
            fail("A->B->A round %u: status register is 0x%x", round, status);
        if (word != ABA_FIRST)
            fail("A->B->A round %u: the failed store left 0x%x", round, word);
    }
    pthread_join(writer, NULL);
}

int main(void)
{
    counters_case();
    lock_case();
    stack_case();
    aba_case();
    printf("exclusive algorithms: %u threads, %u A->B->A rounds, passed\n", WORKERS,
           ABA_ATTEMPTS);
    return 0;
}
