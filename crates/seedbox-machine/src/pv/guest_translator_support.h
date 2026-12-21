/* Scaffolding shared by the guest translator fixtures.
 *
 * Every fixture is one self-checking program that the host runs untranslated
 * (period 0) and translated, and whose report lines must come out
 * byte-identical. This header holds what that shape needs: the statistics
 * prctl, the counters a fixture judges itself with, and the readiness and
 * report lines the host matches.
 *
 * The statistics prctl is the counter oracle. It must refuse an untranslated
 * run and report growing compiled blocks and debits in a translated one, so a
 * run that was never armed cannot pass by checking nothing.
 *
 * A fixture names itself and includes this once:
 *
 *     #define SB_FIXTURE "REGISTERS"
 *     #include "guest_translator_support.h"
 */
#ifndef GUEST_TRANSLATOR_SUPPORT_H
#define GUEST_TRANSLATOR_SUPPORT_H

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/futex.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SB_FIXTURE
#error "define SB_FIXTURE with this fixture's report name before including"
#endif

#if defined(__aarch64__)
#include "dynamic.h"
#define SB_FIXTURE_STATS SB_STATS
/* The ARM64 translator's counters in the order it reports them. `compiled` is
 * its compilation count, named as the AMD64 header names the same quantity. */
struct stats {
    uint64_t hits, misses, compiled, resets, charges, words, emitted, refreshes, pages,
        row_bytes, peak_bytes, collisions, execute_only, abandoned, debits, undefined;
};
_Static_assert(sizeof(struct stats) == SB_STATS_BYTES, "stats layout");
#else
#include "guest_amd64_stats.h"
#define SB_FIXTURE_STATS SB_AMD64_STATS
#endif

static int checks, failures;

/* One result the fixture judged. A failure names itself on the console and is
 * counted, so the report line cannot hide it. */
static inline void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, SB_FIXTURE " FAIL %s\n", what);
        failures++;
    }
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test) do { if (!(test)) { \
    fprintf(stderr, SB_FIXTURE " PREREQUISITE line %d errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

/* The counters as of the last successful read. */
static struct stats counters;

/* Reads the translator's counters into `counters`. True when this task is
 * translated; an untranslated one is refused with EINVAL. */
static inline int stats(void)
{
    int rc = prctl(SB_FIXTURE_STATS, &counters, sizeof(counters), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

/* This image's own translation period. Every image reads it for itself, so a
 * child or an exec'd image judges its own statistics without being told. */
static inline int armed(void)
{
    uint32_t settings[2] = {0};
    int fd = open("/settings", O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && read(fd, settings, sizeof(settings)) == sizeof(settings) &&
            !close(fd));
    return settings[0] != 0;
}

static int sb_active;
static struct stats sb_entry;

/* Checks the counter oracle against this image's period and prints the
 * readiness marker the host's mid-run checkpoint waits for. Setup a fixture
 * needs before its metered work comes before this call. */
static inline void sb_begin(void)
{
    setbuf(stdout, NULL);
    sb_active = armed();
    require(stats() == sb_active);
    sb_entry = counters;
    require(!sb_active || (sb_entry.compiled && sb_entry.debits));
    puts("DYNAMIC READY");
}

/* The counters now, or zeroes on an untranslated run, so a case can compare
 * growth without asking which run it is. */
static inline struct stats counter(void)
{
    struct stats now;
    memset(&now, 0, sizeof(now));
    if (!sb_active)
        return now;
    require(stats());
    return counters;
}

/* The counter oracle again and the fixture's one result line: an unarmed run
 * would have passed every check above. The return value is main's. */
static inline int sb_end(void)
{
    require(stats() == sb_active);
    require(!sb_active || (counters.compiled > sb_entry.compiled &&
                           counters.debits > sb_entry.debits));
    if (failures) {
        fprintf(stderr, SB_FIXTURE " failures=%d of %d\n", failures, checks);
        return 86;
    }
    printf("DYNAMIC " SB_FIXTURE " %d checks\n", checks);
    return 0;
}

/* Waits are for a value another thread or process stores, never for an
 * interval. */
static inline void futex_wake(volatile uint32_t *word)
{
    syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, INT_MAX, NULL, NULL, 0);
}

static inline void futex_wait_while(volatile uint32_t *word, uint32_t value)
{
    while (__atomic_load_n(word, __ATOMIC_ACQUIRE) == value)
        syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, value, NULL, NULL, 0);
}

#endif
