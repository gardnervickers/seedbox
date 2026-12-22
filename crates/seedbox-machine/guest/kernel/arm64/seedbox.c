// SPDX-License-Identifier: GPL-2.0
/* Single-CPU PV ABI 4. Matches seedbox-machine stopped worker; no architectural timer. */
#include <linux/clockchips.h>
#include <linux/clocksource.h>
#include <linux/fs.h>
#include <linux/init.h>
#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/irq.h>
#include <linux/miscdevice.h>
#include <linux/of.h>
#include <linux/of_irq.h>
#include <linux/preempt.h>
#include <linux/sched.h>
#include <linux/sched_clock.h>
#include <linux/sizes.h>
#include <linux/string.h>
#include <linux/uaccess.h>
#include <asm/ptrace.h>
#include <asm/seedbox.h>
#include <asm/sysreg.h>

#define TIME_IPA 0x0a000000UL
#define EVENT_IPA 0x0a010000UL
/* A progress call: getpid with this first argument (guest/progress/progress.c). */
#define SEEDBOX_PROGRESS_NR 172
#define SEEDBOX_PROGRESS_MARK 0x5eedb0c5UL
/* Time syscalls (clock_gettime, clock_getres, gettimeofday). */
#define SEEDBOX_CLOCK_GETTIME_NR 113
#define SEEDBOX_CLOCK_GETRES_NR 114
#define SEEDBOX_GETTIMEOFDAY_NR 169
/* x7 of a syscall the translator makes for itself (the vendor/dynamorio
 * "Seedbox: translator-syscalls" change); arm64 syscalls leave x7 unused. */
#define SEEDBOX_TRANSLATOR_MARK 0x5eedd1a900000000UL
/* Translator syscalls cost this fraction of an application syscall. */
#define SEEDBOX_TRANSLATOR_DIVISOR 10
/* Translator memory and thread-id bookkeeping, which costs nothing. */
#define SEEDBOX_MUNMAP_NR 215
#define SEEDBOX_MMAP_NR 222
#define SEEDBOX_MPROTECT_NR 226
#define SEEDBOX_GETTID_NR 178
struct seedbox_page {
	u64 now, last, bound, abi, deferred_irq_pending, exclusive_epoch;
	u64 syscall_ns;
	u64 x86_only[4];	/* Words 56-80: x86 PIC and virtio publications. */
	u64 preempt_ppm, preempt_seed;
};
static struct seedbox_page *page;
static void __iomem *event;
static u64 early_last;
/* Shared with the stopped VMM, which invalidates reservations on guest exits
 * and device writes. Initialized before the first return to userspace. */
u64 *seedbox_exclusive_epoch;
static struct clock_event_device ce;

u64 notrace seedbox_read(void)
{
	unsigned long flags;
	u64 value, last;
	/* Serialize reads against IRQ clock reads on the one guest CPU. */
	local_irq_save(flags);
	if (unlikely(!page)) {
		value = ++early_last;
		goto out;
	}
again:
	value = READ_ONCE(page->now);
	last = READ_ONCE(page->last);
	if (value <= last)
		value = last + 1;
	if (unlikely(!value))
		panic("seedbox: clock overflow");
	if (value > READ_ONCE(page->bound) ||
	    (!irqs_disabled_flags(flags) && READ_ONCE(page->deferred_irq_pending))) {
		/* Deliver at the yield when the caller permits IRQs. Restore the
		 * caller's state before the unmasked rendezvous, then serialize
		 * the retry against IRQ clock reads again. Masked callers leave
		 * the level pending; the page word makes the next unmasked read
		 * rendezvous even when no deadline remains armed.
		 */
		if (!irqs_disabled_flags(flags)) {
			local_irq_restore(flags);
			local_irq_enable();
			isb();
			writeq(1, event + 24);
			local_irq_disable();
		} else {
			writeq(1, event + 24);
		}
		goto again;
	}
	WRITE_ONCE(page->last, value);
out:
	local_irq_restore(flags);
	return value;
}

/* Reads before the page was mapped advanced early_last, which no bound could
 * stop. Bring LAST up to it now within each run's bound, as a split charge
 * does: at the bound, yield until the host publishes a later one. Interrupts
 * are still masked and the machine has no wake yet, so these are bound yields
 * and leave no trace (a run as short as a nanosecond can end here).
 */
static void __init seedbox_early_charge(void)
{
	u64 last, bound;

	while ((last = READ_ONCE(page->last)) < early_last) {
		bound = READ_ONCE(page->bound);
		if (last < bound)
			WRITE_ONCE(page->last, min(bound, early_last));
		else
			writeq(1, event + 24);
	}
}

/* The preempt fault's draw: one step of a splitmix64 stream kept in kernel
 * memory, so checkpoints continue it, reseeded whenever the host publishes a
 * new seed word (each boot has its own). Zero rate is off. Interrupts are
 * masked so the one-CPU stream advances once per call.
 */
static u64 preempt_seed, preempt_state;
static bool seedbox_preempt_draw(void)
{
	unsigned long flags;
	u64 ppm, seed, z;
	bool hit;

	if (!page)
		return false;
	local_irq_save(flags);
	ppm = READ_ONCE(page->preempt_ppm);
	seed = READ_ONCE(page->preempt_seed);
	if (!ppm) {
		local_irq_restore(flags);
		return false;
	}
	if (seed != preempt_seed) {
		preempt_seed = seed;
		preempt_state = seed;
	}
	z = (preempt_state += 0x9e3779b97f4a7c15ULL);
	z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
	z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
	z ^= z >> 31;
	hit = z % 1000000 < ppm;
	local_irq_restore(flags);
	return hit;
}

/* Charge work through the existing bounded clock rendezvous. Keeping each
 * read bounded also preserves pending IRQ delivery at an exact deadline. The
 * remaining charge survives a rendezvous in guest registers or stack.
 */
static void seedbox_charge(u64 remaining)
{
	struct seedbox_page *p;

	while (remaining) {
		unsigned long flags;
		u64 last, bound, count;

		/* Retain each segment's first read and unmask point for pending IRQs.
		 * New time or IRQs arrive only at a stopped rendezvous; the remaining
		 * reads before the published bound can then be charged together. */
		(void)seedbox_read();
		if (!--remaining)
			break;
		local_irq_save(flags);
		p = READ_ONCE(page);
		if (p && (irqs_disabled_flags(flags) ||
			  !READ_ONCE(p->deferred_irq_pending))) {
			last = READ_ONCE(p->last);
			bound = READ_ONCE(p->bound);
			if (last < bound) {
				count = bound - last;
				if (count > remaining)
					count = remaining;
				WRITE_ONCE(p->last, last + count);
				remaining -= count;
			}
		}
		local_irq_restore(flags);
	}
}

/* Charge one direct reclaim attempt, in sleepable context with no spinlock
 * held. An attempt frees about 32 pages (SWAP_CLUSTER_MAX) when it succeeds, so
 * 100 us is a plausible 1.3 GB/s; 100 fruitless ones reach the next tick. */
void seedbox_reclaim_progress(void)
{
	seedbox_charge(100000);
}

/* The task whose progress call is charging its translated compute, if any.
 * The clock advances only in the kernel, so every tick lands at EL1; a tick
 * that interrupts this charge samples user work. One guest CPU, and no
 * preemption inside the charge. */
static struct task_struct *user_charge;

/* Account the current tick as user time (kernel/time/timer.c): it interrupted
 * a progress charge directly, not a softirq or a nested interrupt. */
bool seedbox_user_tick(void)
{
	return READ_ONCE(user_charge) == current && irq_count() == HARDIRQ_OFFSET;
}

/* Memory commits and thread-id lookups the translator makes for itself depend
 * on its own layout (heap and code-cache page boundaries, TLS setup), not on
 * application work. No translator loop is made only of these, so the clock
 * cannot stall in one. Futex, yield, sleep and signal syscalls are not here:
 * the translator waits in loops made of them. Nor is mremap: the translator
 * emulates the application's brk, and grows the break past its reservation
 * with a marked mremap of its own. It shrinks the break with a marked munmap,
 * which cannot be told from the translator's own, so an application brk shrink
 * is free and never a preemption point.
 */
static bool seedbox_translator_free(unsigned int scno)
{
	switch (scno) {
	case SEEDBOX_MMAP_NR:
	case SEEDBOX_MUNMAP_NR:
	case SEEDBOX_MPROTECT_NR:
	case SEEDBOX_GETTID_NR:
		return true;
	default:
		return false;
	}
}

/* Charge one syscall. Load its price once: throttle/heal changes at a
 * rendezvous affect the next syscall. Some syscalls are not application work
 * at full price. The PV clock disables the vDSO, so time syscalls stand in for
 * vDSO reads and cost only the clock read they make. The translator's own
 * syscalls are bookkeeping and take no preempt draw: its memory and thread-id
 * calls cost nothing, and the rest (thread suspension, signal returns, futex
 * waits) cost a tenth of a syscall, still at least one bounded read. The
 * progress call is classified first, whatever x7 holds.
 */
void seedbox_syscall_progress(struct pt_regs *regs, unsigned int scno)
{
	u64 ns;

	if (scno == SEEDBOX_CLOCK_GETTIME_NR || scno == SEEDBOX_CLOCK_GETRES_NR ||
	    scno == SEEDBOX_GETTIMEOFDAY_NR)
		return;
	ns = page ? READ_ONCE(page->syscall_ns) : 1000;
	/* A progress call stands for the application's own compute: ticks during
	 * its charge are user time. The charge itself is unchanged. */
	if (scno == SEEDBOX_PROGRESS_NR && regs->regs[0] == SEEDBOX_PROGRESS_MARK) {
		WRITE_ONCE(user_charge, current);
		seedbox_charge(ns);
		WRITE_ONCE(user_charge, NULL);
	} else if (regs->regs[7] == SEEDBOX_TRANSLATOR_MARK) {
		if (!seedbox_translator_free(scno))
			seedbox_charge(max(ns / SEEDBOX_TRANSLATOR_DIVISOR, 1ULL));
		return;
	} else {
		seedbox_charge(ns);
	}
	/* Syscall entry runs in process context with IRQs enabled, so a seeded
	 * hit can switch to another runnable thread here, after the charge. */
	if (seedbox_preempt_draw())
		yield();
}

static u64 cs_read(struct clocksource *cs) { return seedbox_read(); }
static struct clocksource cs = {
	.name = "seedbox-pv", .rating = 500, .read = cs_read,
	.mask = CLOCKSOURCE_MASK(64), .flags = CLOCK_SOURCE_IS_CONTINUOUS,
	/* Zero-initialized vdso_clock_mode = VDSO_CLOCKMODE_NONE. */
};
/* A deadline write also deasserts the timer line at the VMM. The interrupt
 * handler nearly always arms the next deadline, so it deasserts on its own
 * only when it armed none: one trapped write per timer interrupt, not two. */
static bool armed;
static int next_event(unsigned long delta, struct clock_event_device *dev)
{
	u64 now = seedbox_read();
	if (U64_MAX - now < delta)
		panic("seedbox: deadline overflow");
	armed = true;
	writeq(now + delta, event);
	return 0;
}
static int shutdown_event(struct clock_event_device *dev)
{
	armed = true;
	writeq(0, event);
	writeq(1, event + 8);
	return 0;
}
static int oneshot_event(struct clock_event_device *dev) { return 0; }
static irqreturn_t timer_irq(int irq, void *dev)
{
	/* The clock core runs with the line still asserted and interrupts
	 * masked; its deadline write deasserts it, and re-asserts for a
	 * deadline already due. */
	armed = false;
	ce.event_handler(&ce);
	if (!armed)
		writeq(1, event + 8);
	return IRQ_HANDLED;
}
void seedbox_idle(void)
{
	unsigned long flags;

	if (unlikely(!event))
		panic("seedbox: idle before PV initialization");
	/*
	 * cpu_do_idle() enters with DAIF.I masked. If the VMM asserts the
	 * timer there, the IRQ can skid after the later DAIFClr instruction;
	 * its interrupted PC then contaminates the stack and entropy pool.
	 * Reach the PV idle exit with IRQs unmasked, before the VMM asserts
	 * the line. No host interrupt is queued while executing this unmask.
	 * Preserve the caller's mask on return, as native cpu_do_idle does.
	 * Both backends use this rendezvous; native KVM WFI is not exposed.
	 */
	local_irq_save(flags);
	dsb(sy);
	local_irq_enable();
	isb();
	writeq(1, event + 16);
	local_irq_restore(flags);
}
void __init seedbox_time_init(void)
{
	struct device_node *node;
	unsigned int irq;
	int err;
	/* Disable EL0 counters, event stream and user timer register access. */
	write_sysreg(0, cntkctl_el1);
	write_sysreg(0, cntv_ctl_el0);
	write_sysreg(0, cntp_ctl_el0);
	isb();
	event = ioremap(EVENT_IPA, SZ_16K);
	page = memremap(TIME_IPA, SZ_16K, MEMREMAP_WB);
	if (!event || !page || READ_ONCE(page->abi) != 4)
		panic("seedbox: PV ABI 4 page unavailable");
	seedbox_exclusive_epoch = &page->exclusive_epoch;
	seedbox_early_charge();
	writeq(4, event + 32);
	node = of_find_compatible_node(NULL, NULL, "seedbox,pv-time-v3");
	if (!node)
		panic("seedbox: missing PV FDT node");
	irq = irq_of_parse_and_map(node, 0);
	of_node_put(node);
	if (!irq)
		panic("seedbox: missing PV SPI");
	err = clocksource_register_hz(&cs, 1000000000);
	if (err)
		panic("seedbox: clocksource registration %d", err);
	sched_clock_register(seedbox_read, 64, 1000000000);
	ce.name = "seedbox-pv";
	ce.features = CLOCK_EVT_FEAT_ONESHOT;
	ce.rating = 500;
	ce.set_next_event = next_event;
	ce.set_state_shutdown = shutdown_event;
	ce.set_state_oneshot = oneshot_event;
	ce.cpumask = cpumask_of(0);
	ce.irq = irq;
	err = request_irq(irq, timer_irq, IRQF_TIMER, "seedbox-pv", &ce);
	if (err)
		panic("seedbox: request_irq %d", err);
	clockevents_config_and_register(&ce, 1000000000, 1, 0x7fffffff);
	pr_info("seedbox: PV clock and SPI %u ready\n", irq);
}

/*
 * Breakpoints (docs/breakpoints.md). A write of a name to /dev/seedbox/break
 * copies it into the shared page and stops at the worker. The worker holds the
 * machine there when the oracle declared the name, so the write returns only
 * once the oracle resumes it. One trailing newline is ignored so that echo
 * works; any other byte outside [a-z0-9_.-] fails the write with EINVAL.
 */
#define SEEDBOX_BREAK_NAME 128
#define SEEDBOX_BREAK_MAX 64
/* Fixed so that the supervisor can create the node in an application /dev
 * (SBX_BREAK_MINOR in guest_environment.h); outside the dynamic range. */
#define SEEDBOX_BREAK_MINOR 243
static ssize_t break_write(struct file *file, const char __user *buf,
			   size_t len, loff_t *pos)
{
	char name[SEEDBOX_BREAK_MAX + 1];
	unsigned long flags;
	size_t n, i;

	if (len == 0 || len > SEEDBOX_BREAK_MAX + 1)
		return -EINVAL;
	if (copy_from_user(name, buf, len))
		return -EFAULT;
	n = name[len - 1] == '\n' ? len - 1 : len;
	if (n == 0 || n > SEEDBOX_BREAK_MAX)
		return -EINVAL;
	for (i = 0; i < n; i++) {
		char c = name[i];

		if (!((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') ||
		      c == '_' || c == '.' || c == '-'))
			return -EINVAL;
	}
	/* One CPU: nothing else writes the name between the copy and the stop. */
	local_irq_save(flags);
	memcpy((char *)page + SEEDBOX_BREAK_NAME, name, n);
	writeq(n, event + 48);
	local_irq_restore(flags);
	return len;
}
static const struct file_operations break_fops = {
	.write = break_write,
	.llseek = noop_llseek,
};
static struct miscdevice break_device = {
	.minor = SEEDBOX_BREAK_MINOR,
	.name = "seedbox-break",
	.nodename = "seedbox/break",
	.mode = 0222,
	.fops = &break_fops,
};
static int __init seedbox_break_init(void)
{
	return misc_register(&break_device);
}
device_initcall(seedbox_break_init);

/* The EL0 clock fast path's yield at the run's bound (seedbox_fast.c), the
 * masked one seedbox_read makes. Appended in .seedbox.text under a name that
 * kallsyms leaves out, so no existing kernel address moves. */
__section(".seedbox.text") noinline void __efistub_seedbox_fast_yield(void)
{
	writeq(1, event + 24);
}

/*
 * The transmit notify log (worker/mod.rs): the host publishes its capacity at
 * page byte 192 (zero: no log), the guest counts its entries at 200 and the
 * host empties it at the guest's next exit, reading each notify's frames with
 * its clock, as if the notify had trapped there. A notify is logged only when
 * the trap would have nothing to deliver or stop: the clock is before the
 * bound (no run end, timer or disk completion due) and no interrupt waits.
 * drivers/virtio/virtio_mmio.c (__efistub_seedbox_vm_notify) checks the ring.
 * Appended in .seedbox.text under a name kallsyms leaves out.
 */
#define SEEDBOX_TRANSMIT_LOG 192
struct seedbox_transmit_log {
	u64 capacity, count;
	struct {
		u64 last, avail;
	} entry[];
};
__section(".seedbox.text") noinline bool __efistub_seedbox_log_transmit(u16 avail)
{
	struct seedbox_transmit_log *log;
	unsigned long flags;
	u64 last, count;
	bool logged = false;

	if (unlikely(!page))
		return false;
	log = (void *)page + SEEDBOX_TRANSMIT_LOG;
	/* One CPU: nothing else appends between the count's read and write. */
	local_irq_save(flags);
	last = READ_ONCE(page->last);
	count = READ_ONCE(log->count);
	if (last < READ_ONCE(page->bound) && !READ_ONCE(page->deferred_irq_pending) &&
	    count < READ_ONCE(log->capacity)) {
		WRITE_ONCE(log->entry[count].last, last);
		WRITE_ONCE(log->entry[count].avail, avail);
		WRITE_ONCE(log->count, count + 1);
		logged = true;
	}
	local_irq_restore(flags);
	return logged;
}

/*
 * The clockevent without a trap (worker/mod.rs, TIMER_DEADLINE). Once the
 * host enables it (byte 120; a timer policy that draws per arm does not), an
 * arm with IRQs masked stores its deadline at byte 112 and makes it the
 * guest's own limit: the bound and the wake become the earlier of it and the
 * host's, which leave the timer out (bytes 1232 and 1240). The host reads the
 * deadline at the guest's next exit and pulses the timer line, an edge, when
 * it is due. The arm still traps while an interrupt waits for the guest (the
 * trapped arm drops a tick it replaces), and an arm with IRQs enabled is the
 * old next_event whole, so it traps where it did. In .seedbox.text under
 * names kallsyms leaves out; the clock fast path installs it, and next_event
 * is reached only indirectly, so no existing kernel address moves.
 */
#define SEEDBOX_TIMER_DEADLINE 112
#define SEEDBOX_TIMER_ENABLE 120
#define SEEDBOX_HOST_BOUND 1232
#define SEEDBOX_HOST_WAKE 1240
#define SEEDBOX_WAKE 104
#define seedbox_word(byte) (*(u64 *)((void *)page + (byte)))

__section(".seedbox.text") noinline
int __efistub_seedbox_next_event(unsigned long delta, struct clock_event_device *dev)
{
	int (*trapped)(unsigned long, struct clock_event_device *) = next_event;
	u64 now, deadline;

	if (irqs_disabled()) {
		now = seedbox_read();
		if (U64_MAX - now < delta)
			panic("seedbox: deadline overflow");
		deadline = now + delta;
		armed = true;
		if (READ_ONCE(page->deferred_irq_pending)) {
			writeq(deadline, event);
			return 0;
		}
		WRITE_ONCE(seedbox_word(SEEDBOX_TIMER_DEADLINE), deadline);
		WRITE_ONCE(page->bound, min(READ_ONCE(seedbox_word(SEEDBOX_HOST_BOUND)), deadline));
		WRITE_ONCE(seedbox_word(SEEDBOX_WAKE),
			   min(READ_ONCE(seedbox_word(SEEDBOX_HOST_WAKE)), deadline));
		return 0;
	}
	/* No direct caller that could change how next_event is compiled or placed. */
	OPTIMIZER_HIDE_VAR(trapped);
	return trapped(delta, dev);
}

/* Arm the clockevent in the page from now on, if the host enables it. */
__section(".seedbox.text") noinline void __efistub_seedbox_timer_install(void)
{
	if (READ_ONCE(ce.set_next_event) != __efistub_seedbox_next_event &&
	    page && READ_ONCE(seedbox_word(SEEDBOX_TIMER_ENABLE)))
		WRITE_ONCE(ce.set_next_event, __efistub_seedbox_next_event);
}
