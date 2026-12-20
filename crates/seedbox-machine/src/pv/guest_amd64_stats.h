/* AMD64 accounting probes. Keep the sampling syscall inside the measured
 * assembly so compiler-generated transfers cannot change the debit count. */
#ifndef GUEST_AMD64_STATS_H
#define GUEST_AMD64_STATS_H

#include <stdint.h>
#include "amd64.h"

struct stats {
    uint64_t charges, compiled, hits, links, resets, draws, pieces, debits;
};
_Static_assert(sizeof(struct stats) == SB_AMD64_STATS_BYTES, "stats layout");

/* prctl(SB_AMD64_STATS, rsi, rdx, 0, 0) with the first argument in RDI. */
#define QUERY "mov $157,%eax\nxor %r10d,%r10d\nxor %r8d,%r8d\nsyscall\n"
#endif
