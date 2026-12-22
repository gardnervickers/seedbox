/* Host model for the ARM guest kernel's syscall charging (guest/kernel/arm64/seedbox.c).
 * Each rendezvous publishes the guest's clock and opens a further window. */
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

typedef uint64_t u64;
#define noinstr
#define __init
#define __iomem
#define unlikely(x) (x)
#define panic(...) abort()
#define max(a, b) ((a) > (b) ? (a) : (b))
#define min(a, b) ((a) < (b) ? (a) : (b))
struct clock_event_device { int unused; };
struct task_struct { int pid; };
static struct task_struct tasks[2], *current = &tasks[0];
#define HARDIRQ_OFFSET (1UL << 16)
#define SOFTIRQ_OFFSET (1UL << 8)
static unsigned long preempt, nesting;
#define irq_count() preempt
static unsigned int user_ticks, system_ticks;

static unsigned long irq_flags;
static unsigned int writes;
/* Clock setup yields with interrupts masked; a charge only unmasked. */
static bool masked_yields;
static u64 window;
static char registers[64];
#define local_irq_save(saved) do { (saved) = irq_flags; irq_flags |= 128; } while (0)
#define arch_local_irq_save() ({ unsigned long saved = irq_flags; irq_flags |= 128; saved; })
#define arch_local_irq_enable local_irq_enable
#define arch_local_irq_disable local_irq_disable
#define arch_local_irq_restore local_irq_restore
#define arch_irqs_disabled_flags irqs_disabled_flags
#define local_irq_enable() do { irq_flags &= ~128UL; } while (0)
#define local_irq_disable() do { irq_flags |= 128; } while (0)
#define local_irq_restore(saved) do { irq_flags = (saved); } while (0)
#define irqs_disabled_flags(saved) ((saved) & 128)
#define isb() ((void)0)
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) do { (x) = (v); } while (0)
static void writeq(unsigned long value, volatile void *address);
static unsigned int yields;
static void yield(void);

#include "charge.c"

static struct seedbox_page storage;

static void writeq(unsigned long value, volatile void *address)
{
	/* Only the unmasked yield rendezvous is reachable from a charge. */
	assert(value == 1 && address == (void *)(registers + 24));
	assert(irq_flags == 0 || masked_yields);
	assert(storage.last == storage.bound);
	++writes;
	storage.now = storage.last;
	storage.bound += window;
	/* Each rendezvous takes a tick in hard IRQ context on top of `nesting`. */
	preempt = nesting + HARDIRQ_OFFSET;
	if (seedbox_user_tick())
		++user_ticks;
	else
		++system_ticks;
	preempt = 0;
}

/* A preempt hit switches threads only after a charge, never inside one. */
static void yield(void)
{
	assert(user_charge == NULL);
	++yields;
}

static void reset(u64 cost, u64 bound, u64 next_window)
{
	storage = (struct seedbox_page){ .bound = bound, .syscall_ns = cost, .abi = 3 };
	page = &storage;
	event = registers;
	window = next_window;
	writes = user_ticks = system_ticks = yields = 0;
	masked_yields = false;
	irq_flags = 0;
	nesting = 0;
	current = &tasks[0];
}

int main(void)
{
	(void)&ce; /* registration state outside the charge model */
	/* An application syscall charges the published price. */
	reset(1000, UINT64_MAX, 0);
	seedbox_syscall_progress(63);
	assert(storage.last == 1000 && writes == 0);

	/* Time syscalls stand in for vDSO reads: only their own clock read costs. */
	reset(1000, UINT64_MAX, 0);
	seedbox_syscall_progress(SEEDBOX_CLOCK_GETTIME_NR);
	seedbox_syscall_progress(SEEDBOX_CLOCK_GETRES_NR);
	seedbox_syscall_progress(SEEDBOX_GETTIMEOFDAY_NR);
	assert(storage.last == 0 && writes == 0);
	(void)seedbox_read();
	assert(storage.last == 1);

	/* A charge crossing the bound yields there and continues in later windows. */
	reset(1000, 300, 300);
	seedbox_syscall_progress(63);
	assert(storage.last == 1000 && writes == 3);
	/* Ticks during an ordinary syscall's charge are system time. */
	assert(user_ticks == 0 && system_ticks == 3);

	/* A block-credit charge costs the same, but its ticks are user time. */
	reset(1000, 300, 300);
	sb_boundary_charge();
	assert(storage.last == 1000 && user_ticks == 3 && system_ticks == 0);
	/* Only while the charge runs: a later read's tick is system time. */
	storage.last = storage.bound;
	(void)seedbox_read();
	assert(user_ticks == 3 && system_ticks == 1);
	/* A tick nested in a softirq is not user time. */
	reset(1000, 300, 300);
	nesting = SOFTIRQ_OFFSET;
	sb_boundary_charge();
	assert(user_ticks == 0 && system_ticks == 3);
	assert(yields == 0);

	/* A certain preempt hit yields once per charge, after it; time syscalls
	 * charge nothing and draw none. */
	reset(1000, 300, 300);
	storage.preempt_ppm = 1000000;
	storage.preempt_seed = 1;
	sb_boundary_charge();
	seedbox_syscall_progress(63);
	seedbox_syscall_progress(SEEDBOX_CLOCK_GETTIME_NR);
	assert(yields == 2 && storage.last == 2000);

	/* A turn of a relaxation loop charges one read. With interrupts masked it
	 * yields at the bound without unmasking them. */
	reset(1000, 2, 2);
	irq_flags = 128;
	masked_yields = true;
	for (int i = 0; i < 5; i++)
		seedbox_cpu_relax();
	assert(storage.last == 5 && writes == 2 && irq_flags == 128);
	/* Before the page is mapped it charges nothing, now or at clock setup. */
	reset(1000, UINT64_MAX, 0);
	page = NULL;
	seedbox_cpu_relax();
	assert(early_last == 0);

	/* Reads before the page was mapped are charged at clock setup within
	 * each published bound, interrupts masked: runs of 3 ns from a boot at
	 * 0 yield at 3 and 6 and the clock reaches the early reads' 8. */
	reset(1000, 3, 3);
	page = NULL;
	for (int i = 0; i < 8; i++)
		(void)seedbox_read();
	page = &storage;
	irq_flags = 128;
	masked_yields = true;
	seedbox_early_charge();
	assert(storage.last == 8 && writes == 2);
	/* A run long enough takes them at once, as before. */
	reset(1000, UINT64_MAX, 0);
	irq_flags = 128;
	seedbox_early_charge();
	assert(storage.last == 8 && writes == 0);
	/* A boot after them keeps its own clock. */
	reset(1000, UINT64_MAX, 0);
	storage.last = 20;
	seedbox_early_charge();
	assert(storage.last == 20 && writes == 0);
	return 0;
}
