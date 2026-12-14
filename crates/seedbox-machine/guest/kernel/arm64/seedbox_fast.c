// SPDX-License-Identifier: GPL-2.0
/*
 * EL0 fast path for clock_gettime and gettimeofday (seedbox_vector.S: before
 * kernel_entry, IRQs masked, sp_el0 = current). It does what the syscall does
 * on its common path and nothing else: one PV clock read that needs no
 * rendezvous, the timekeeper readers' arithmetic (seedbox_fast_timespec, in
 * timekeeping.c), the same user stores. Anything else returns nonzero with no
 * state changed, and the vector takes the full syscall: a read that would
 * yield for the machine itself (past its own wake, or with a deferred IRQ for
 * this unmasked caller), syscall work (seccomp, tracing, single-step), pending
 * exit work, another clock or a timezone, or a store that faults (the copy
 * runs with page faults disabled; the full syscall rewrites the same bytes and
 * takes the fault).
 *
 * A read past only the run's bound yields here, masked, as seedbox_read does
 * for a masked caller, and goes on. Where the host ends a run must leave no
 * trace, and declining there would: the full path leaves a different kernel
 * stack behind. An interrupt the host raises at that yield waits in
 * deferred_irq_pending, and the syscall takes it.
 *
 * Everything here is in .seedbox.text, after all existing kernel text, and
 * defines no data, exception-table entries or strings, so no existing kernel
 * address moves (see seedbox_vector.S).
 */
#include <linux/sched.h>
#include <linux/thread_info.h>
#include <linux/time64.h>
#include <linux/uaccess.h>
#include <asm/seedbox.h>

/* The PV page (seedbox.c), reached through the exported epoch pointer so
 * seedbox.o stays as it is. Word 104 is the machine's own next wake (timer
 * or disk); the bound is the earlier of it and the run's end. */
struct seedbox_fast_page {
	u64 now, last, bound, abi, deferred_irq_pending, exclusive_epoch;
	u64 syscall_ns, x86_only[4], preempt_ppm, preempt_seed, wake;
};

#define SEEDBOX_FAST_FLAGS (_TIF_SYSCALL_WORK | _TIF_WORK_MASK | _TIF_SINGLESTEP | \
			    _TIF_MTE_ASYNC_FAULT)
#define SEEDBOX_FAST __section(".seedbox.text") noinline

static SEEDBOX_FAST bool __efistub_seedbox_fast_put(u64 addr, u64 first, u64 second)
{
	u64 words[2] = { first, second };
	unsigned long left;

	if ((addr & 7) || (addr >> 48) || !access_ok((void __user *)addr, sizeof(words)))
		return false;
	pagefault_disable();
	left = raw_copy_to_user((void __user *)addr, words, sizeof(words));
	pagefault_enable();
	return !left;
}

SEEDBOX_FAST int __efistub_seedbox_fast_syscall(u64 a0, u64 a1, u64 nr)
{
	u64 *epoch = READ_ONCE(seedbox_exclusive_epoch);
	struct seedbox_fast_page *p;
	struct timespec64 ts;
	u64 value, last;

	if (unlikely(!epoch))
		return 1;
	__efistub_seedbox_timer_install();
	p = container_of(epoch, struct seedbox_fast_page, exclusive_epoch);
	if (read_thread_flags() & SEEDBOX_FAST_FLAGS)
		return 1;
	for (;;) {
		if (READ_ONCE(p->deferred_irq_pending))
			return 1;
		/* seedbox_read() without its side effect until the result is certain. */
		value = READ_ONCE(p->now);
		last = READ_ONCE(p->last);
		if (value <= last)
			value = last + 1;
		if (unlikely(!value) || value > READ_ONCE(p->wake))
			return 1;
		if (value <= READ_ONCE(p->bound))
			break;
		__efistub_seedbox_fast_yield();
	}
	if (nr == 113) {
		if (!__efistub_seedbox_fast_timespec((int)a0, value, &ts) ||
		    !__efistub_seedbox_fast_put(a1, ts.tv_sec, ts.tv_nsec))
			return 1;
	} else {
		/* gettimeofday(tv, NULL): the timezone copy stays on the full path. */
		if (!a0 || a1 || !__efistub_seedbox_fast_timespec(CLOCK_REALTIME, value, &ts) ||
		    !__efistub_seedbox_fast_put(a0, ts.tv_sec, ts.tv_nsec / 1000))
			return 1;
	}
	WRITE_ONCE(p->last, value);
	return 0;
}
