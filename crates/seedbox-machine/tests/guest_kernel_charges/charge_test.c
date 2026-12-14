/* Host model for the ARM guest kernel's syscall charging (guest/kernel/arm64/seedbox.c).
 * Each rendezvous publishes the guest's clock and opens a further window. */
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

typedef uint64_t u64;
#define notrace
#define __init
#define __iomem
#define unlikely(x) (x)
#define panic(...) abort()
#define max(a, b) ((a) > (b) ? (a) : (b))
#define min(a, b) ((a) < (b) ? (a) : (b))
struct pt_regs { unsigned long regs[31]; };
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

static struct pt_regs regs;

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
	regs = (struct pt_regs){ { 0 } };
}

int main(void)
{
	(void)&ce; /* registration state outside the charge model */
	/* An application syscall charges the published price. */
	reset(1000, UINT64_MAX, 0);
	seedbox_syscall_progress(&regs, 63);
	assert(storage.last == 1000 && writes == 0);

	/* Time syscalls stand in for vDSO reads: only their own clock read costs. */
	reset(1000, UINT64_MAX, 0);
	seedbox_syscall_progress(&regs, SEEDBOX_CLOCK_GETTIME_NR);
	seedbox_syscall_progress(&regs, SEEDBOX_CLOCK_GETRES_NR);
	seedbox_syscall_progress(&regs, SEEDBOX_GETTIMEOFDAY_NR);
	assert(storage.last == 0 && writes == 0);
	(void)seedbox_read();
	assert(storage.last == 1);

	/* The translator's own syscalls cost a tenth, scaled by throttle. */
	reset(1000, UINT64_MAX, 0);
	regs.regs[7] = SEEDBOX_TRANSLATOR_MARK;
	seedbox_syscall_progress(&regs, 98);
	assert(storage.last == 100);
	storage.syscall_ns = 4000;
	seedbox_syscall_progress(&regs, 98);
	assert(storage.last == 500);
	/* Still at least one bounded read, so pending interrupts are delivered. */
	storage.syscall_ns = 5;
	seedbox_syscall_progress(&regs, 98);
	assert(storage.last == 501);
	/* Another x7 value is an application syscall at full price. */
	regs.regs[7] = SEEDBOX_TRANSLATOR_MARK + 1;
	seedbox_syscall_progress(&regs, 98);
	assert(storage.last == 506);

	/* A charge crossing the bound yields there and continues in later windows. */
	reset(1000, 300, 300);
	seedbox_syscall_progress(&regs, 63);
	assert(storage.last == 1000 && writes == 3);
	/* Ticks during an ordinary syscall's charge are system time. */
	assert(user_ticks == 0 && system_ticks == 3);

	/* A progress call charges the same, but its ticks are user time. */
	reset(1000, 300, 300);
	regs.regs[0] = SEEDBOX_PROGRESS_MARK;
	seedbox_syscall_progress(&regs, SEEDBOX_PROGRESS_NR);
	assert(storage.last == 1000 && user_ticks == 3 && system_ticks == 0);
	/* Only while the charge runs: a later read's tick is system time. */
	storage.last = storage.bound;
	(void)seedbox_read();
	assert(user_ticks == 3 && system_ticks == 1);
	/* getpid without the mark, and the mark on another syscall, are ordinary. */
	seedbox_syscall_progress(&(struct pt_regs){ { 0 } }, SEEDBOX_PROGRESS_NR);
	seedbox_syscall_progress(&regs, 63);
	assert(user_ticks == 3);
	/* A tick nested in a softirq is not user time. */
	reset(1000, 300, 300);
	regs.regs[0] = SEEDBOX_PROGRESS_MARK;
	nesting = SOFTIRQ_OFFSET;
	seedbox_syscall_progress(&regs, SEEDBOX_PROGRESS_NR);
	assert(user_ticks == 0 && system_ticks == 3);
	assert(yields == 0);

	/* A certain preempt hit yields once per charged application syscall,
	 * progress calls included, after the charge; time syscalls charge nothing
	 * and draw none. */
	reset(1000, 300, 300);
	storage.preempt_ppm = 1000000;
	storage.preempt_seed = 1;
	regs.regs[0] = SEEDBOX_PROGRESS_MARK;
	seedbox_syscall_progress(&regs, SEEDBOX_PROGRESS_NR);
	seedbox_syscall_progress(&(struct pt_regs){ { 0 } }, 63);
	seedbox_syscall_progress(&regs, SEEDBOX_CLOCK_GETTIME_NR);
	assert(yields == 2 && storage.last == 2000);

	/* The translator's memory and thread-id syscalls cost nothing, not even a
	 * read, and no marked translator syscall draws, charged or not: the stream
	 * is where it was. An application brk shrink, which the translator
	 * emulates with a marked munmap, is free in the same way. */
	reset(1000, 300, 300);
	storage.preempt_ppm = 1000000;
	storage.preempt_seed = 1;
	u64 stream = preempt_state;
	regs.regs[7] = SEEDBOX_TRANSLATOR_MARK;
	/* arm64 mprotect, mmap, munmap and gettid, spelled out rather than taken
	 * from the kernel's constants. */
	seedbox_syscall_progress(&regs, 226);
	seedbox_syscall_progress(&regs, 222);
	seedbox_syscall_progress(&regs, 215);
	seedbox_syscall_progress(&regs, 178);
	assert(storage.last == 0 && writes == 0 && yields == 0);
	/* Any other marked syscall costs a tenth without a draw: a futex wait,
	 * the mremap with which the translator grows an emulated application
	 * brk, and madvise, which the translator never makes for itself. */
	seedbox_syscall_progress(&regs, 98);
	assert(storage.last == 100 && yields == 0);
	seedbox_syscall_progress(&regs, 216);
	assert(storage.last == 200 && yields == 0);
	seedbox_syscall_progress(&regs, 233);
	assert(storage.last == 300 && yields == 0);
	/* So is the translator's own getpid, which lacks the progress mark. */
	seedbox_syscall_progress(&regs, SEEDBOX_PROGRESS_NR);
	assert(storage.last == 400 && yields == 0 && user_ticks == 0);
	assert(preempt_state == stream);
	/* The same syscalls without the mark are application work. */
	regs.regs[7] = 0;
	seedbox_syscall_progress(&regs, 226);
	assert(storage.last == 1400 && yields == 1);
	seedbox_syscall_progress(&regs, 178);
	assert(storage.last == 2400 && yields == 2);

	/* The progress client does not set x7, so a stale mark can reach its
	 * getpid: it keeps the full charge, user ticks and the draw. */
	reset(1000, 300, 300);
	storage.preempt_ppm = 1000000;
	storage.preempt_seed = 1;
	regs.regs[0] = SEEDBOX_PROGRESS_MARK;
	regs.regs[7] = SEEDBOX_TRANSLATOR_MARK;
	seedbox_syscall_progress(&regs, SEEDBOX_PROGRESS_NR);
	assert(storage.last == 1000 && user_ticks == 3 && system_ticks == 0);
	assert(yields == 1);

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
