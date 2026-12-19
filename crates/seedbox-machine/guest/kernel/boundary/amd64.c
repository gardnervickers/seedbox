// SPDX-License-Identifier: GPL-2.0
/* Linux lends the stopped task, its architectural frame and resident pages
 * to the Rust translator. This guest has a single CPU and no kernel preemption.
 * A task never shares its writable cache state with a child. */
#include <linux/entry-common.h>
#include <linux/file.h>
#include <linux/mm.h>
#include <linux/mman.h>
#include <linux/random.h>
#include <linux/sched/signal.h>
#include <linux/shmem_fs.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <asm/sb_amd64.h>
#include <asm/trap_pf.h>
#include <asm/traps.h>
#include "sb_text.h"

#define SB_SLOTS 8192
#define SB_SLOT_SIZE 512
#define SB_PAGES (SB_SLOTS * SB_SLOT_SIZE / PAGE_SIZE)
#define SB_LENGTH ((SB_PAGES + 1) * PAGE_SIZE)
#define owner (current->thread.sb)

struct sb_state;
struct sb_slot;
struct sb_control;

struct sb_guest {
	struct sb_cache *context;
};

struct sb_stats {
	u64 fields[SB_AMD64_STATS_BYTES / sizeof(u64)];
};

struct sb_stamp {
	u64 switches, text, generation;
};

enum sb_reason {
	SB_READY, SB_RETRY, SB_UNMAPPED, SB_INACCESSIBLE, SB_DENIED, SB_TRUNCATED,
	SB_TOO_LONG, SB_UNSUPPORTED, SB_INVALID, SB_ALLOCATION
};

struct sb_outcome {
	u64 address;
	enum sb_reason reason;
	u32 bytes;
};

struct sb_cache {
	struct sb_guest io;
	struct sb_state *state;
	struct sb_control *control;
	struct file *store;
	unsigned long base;
	struct page *control_page;
	struct page *pages[SB_PAGES];
};

static_assert(PAGE_SIZE == 4096);
static_assert(sizeof(struct pt_regs) == 168);
static_assert(offsetof(struct pt_regs, ax) == 80 && offsetof(struct pt_regs, ip) == 128);
static_assert(offsetof(struct pt_regs, flags) == 144 && offsetof(struct pt_regs, sp) == 152);
static_assert(sizeof(struct sb_stamp) == 24);
static_assert(offsetof(struct sb_stamp, text) == 8);
static_assert(offsetof(struct sb_stamp, generation) == 16);
static_assert(sizeof(struct sb_outcome) == 16);
static_assert(offsetof(struct sb_outcome, reason) == 8);
static_assert(offsetof(struct sb_outcome, bytes) == 12);
static_assert(sizeof(struct sb_cache) % 8 == 0);

extern size_t sb_state_size(void);
extern void sb_init(struct sb_state *, struct sb_control *, u64, u32, u16, u64);
extern const struct sb_stats *sb_snapshot(struct sb_state *, const struct sb_control *);
extern void sb_transfer(struct sb_state *);
extern struct sb_outcome sb_dispatch(struct sb_state *, struct sb_guest *,
				     struct sb_control *, struct pt_regs *);
extern int sb_recover(struct sb_state *, const struct sb_guest *,
		      const struct sb_control *, struct pt_regs *, unsigned int);

const struct sb_slot *sb_pinned(const struct sb_guest *, u16);
struct sb_slot *sb_allocate(struct sb_guest *, u16);
struct sb_stamp sb_observe(void);
bool sb_read_code(u64, u8 *, size_t);

long sb_arm_amd64(unsigned long period, unsigned long capacity, unsigned long reserved)
{
	if (!period || period > U32_MAX || capacity > SB_SLOTS || reserved)
		return -EINVAL;
	if (owner.period)
		return -EBUSY;
	owner.period = period;
	owner.capacity = capacity ? capacity : SB_SLOTS;
	return 0;
}

long sb_amd64_stats(unsigned long out, unsigned long size)
{
	struct sb_cache *d = owner.cache;
	const struct sb_stats *stats;

	if (!d || size != sizeof(*stats))
		return -EINVAL;
	stats = sb_snapshot(d->state, d->control);
	return copy_to_user((void __user *)out, stats, size) ? -EFAULT : 0;
}

static __noreturn void failed(unsigned long ip, const char *reason, unsigned int value)
{
	pr_err("pv-translator: amd64 task %d (%s) at %#lx: %s (%#x)\n",
	       current->pid, current->comm, ip, reason, value);
	do_group_exit(125 << 8);
}

static void destroy(struct sb_cache *d)
{
	unsigned int i;

	if (d->base) {
		struct mm_struct *mm = current->mm;
		struct vm_area_struct *vma;
		VMA_ITERATOR(vmi, mm, d->base);

		mmap_write_lock(mm);
		for_each_vma_range(vmi, vma, d->base + SB_LENGTH)
			if (vma->vm_file == d->store)
				vm_flags_clear(vma, VM_SEALED);
		do_munmap(mm, d->base, SB_LENGTH, NULL);
		mmap_write_unlock(mm);
	}
	if (d->control_page)
		put_page(d->control_page);
	for (i = 0; i < SB_PAGES; ++i)
		if (d->pages[i])
			put_page(d->pages[i]);
	if (d->store)
		fput(d->store);
	kvfree(d);
}

void sb_amd64_release(void)
{
	struct sb_cache *d = owner.cache;

	owner.cache = NULL;
	owner.active = false;
	if (d)
		destroy(d);
}

static int setup(struct sb_cache *d)
{
	struct mm_struct *mm = current->mm;
	struct file *file;
	struct page *page;
	struct vm_area_struct *vma;
	unsigned long base, addr, populate = 0;
	int err = 0;

	file = shmem_file_setup("pv-amd64", SB_LENGTH, VM_NORESERVE);
	if (IS_ERR(file))
		return PTR_ERR(file);
	d->store = file;
	page = shmem_read_mapping_page(file->f_mapping, 0);
	if (IS_ERR(page))
		return PTR_ERR(page);
	d->control_page = page;
	d->control = page_address(page);
	set_page_dirty(page);

	/* Only the first page is writable in userspace. Code and its recovery
	 * rows are written through the kernel alias while this task is stopped. */
	if (mmap_write_lock_killable(mm))
		return -EINTR;
	base = do_mmap(file, 0, SB_LENGTH, PROT_NONE, MAP_SHARED, 0, 0, &populate, NULL);
	if (IS_ERR_VALUE(base)) {
		err = (long)base;
		goto unlock;
	}
	d->base = base;
	addr = do_mmap(file, base, PAGE_SIZE, PROT_READ | PROT_WRITE,
		       MAP_SHARED | MAP_FIXED, 0, 0, &populate, NULL);
	if (IS_ERR_VALUE(addr)) {
		err = (long)addr;
		goto unlock;
	}
	addr = do_mmap(file, base + PAGE_SIZE, SB_LENGTH - PAGE_SIZE,
		       PROT_READ | PROT_EXEC, MAP_SHARED | MAP_FIXED, 0, 1,
		       &populate, NULL);
	if (IS_ERR_VALUE(addr)) {
		err = (long)addr;
		goto unlock;
	}
	{
		VMA_ITERATOR(vmi, mm, base);
		unsigned long pos = base;

		for_each_vma_range(vmi, vma, base + SB_LENGTH) {
			if (vma->vm_start != pos || vma->vm_file != file) {
				err = -EINVAL;
				break;
			}
			vm_flags_clear(vma, pos == base ? VM_MAYEXEC : VM_MAYWRITE);
			vm_flags_set(vma, VM_DONTCOPY | VM_DONTDUMP | VM_DONTEXPAND | VM_SEALED);
			pos = vma->vm_end;
		}
		if (!err && pos != base + SB_LENGTH)
			err = -EINVAL;
	}
unlock:
	mmap_write_unlock(mm);
	return err;
}

static bool prepare(unsigned long pc)
{
	struct sb_cache *d;
	int err;

	d = kvzalloc(size_add(sizeof(*d), sb_state_size()), GFP_KERNEL_ACCOUNT);
	if (!d)
		failed(pc, "task state", ENOMEM);
	d->io.context = d;
	d->state = (void *)(d + 1);
	err = setup(d);
	if (err) {
		destroy(d);
		if (err == -EINTR && fatal_signal_pending(current))
			return false;
		failed(pc, "cache mapping", -err);
	}
	sb_init(d->state, d->control, d->base, owner.period, owner.capacity, get_random_u64());
	owner.cache = d;
	return true;
}

const struct sb_slot *sb_pinned(const struct sb_guest *io, u16 id)
{
	unsigned int off = id * SB_SLOT_SIZE;
	struct page *page = id < SB_SLOTS ? io->context->pages[off / PAGE_SIZE] : NULL;

	return page ? page_address(page) + offset_in_page(off) : NULL;
}

struct sb_slot *sb_allocate(struct sb_guest *io, u16 id)
{
	struct sb_cache *d = io->context;
	unsigned int off = id * SB_SLOT_SIZE, n = off / PAGE_SIZE;
	struct page *page;

	if (id >= SB_SLOTS)
		return NULL;
	page = d->pages[n];
	if (!page) {
		page = shmem_read_mapping_page(d->store->f_mapping, n + 1);
		if (IS_ERR(page))
			return NULL;
		set_page_dirty(page);
		d->pages[n] = page;
	}
	return page_address(page) + offset_in_page(off);
}

struct sb_stamp sb_observe(void)
{
	return (struct sb_stamp) {
		.switches = current->nvcsw + current->nivcsw,
		.text = sb_text_generation(),
		.generation = READ_ONCE(current->mm->sb_generation),
	};
}

bool sb_read_code(u64 pc, u8 *out, size_t n)
{
	if (n > PAGE_SIZE - offset_in_page(pc))
		return false;
	if (!copy_from_user(out, (const void __user *)pc, n))
		return true;
	return access_process_vm(current, pc, out, n, FOLL_FORCE) == n;
}

void sb_amd64_transfer(void)
{
	if (owner.cache)
		sb_transfer(owner.cache->state);
}

bool sb_user_enter(struct pt_regs *regs, unsigned int kind)
{
	struct sb_cache *d = owner.cache;
	int consumed = sb_recover(d->state, &d->io, d->control, regs, kind);

	if (unlikely(consumed < 0)) {
		local_irq_enable();
		failed(regs->ip, "invalid cache entry", kind);
	}
	return consumed;
}

/* An unsuccessful instruction fetch is attributed to the application
 * instruction, even when it was the next page that could not be read. */
static void fetch_fault(struct pt_regs *regs, struct sb_outcome out)
{
	void __user *addr = (void __user *)out.address;

	regs->orig_ax = -1;
	if (out.reason == SB_TOO_LONG) {
		current->thread.trap_nr = X86_TRAP_GP;
		current->thread.error_code = 0;
		force_sig(SIGSEGV);
		return;
	}
	current->thread.trap_nr = X86_TRAP_PF;
	current->thread.cr2 = out.address;
	current->thread.error_code = X86_PF_INSTR | X86_PF_USER;
	if (out.reason == SB_DENIED || out.address >= TASK_SIZE_MAX)
		current->thread.error_code |= X86_PF_PROT;
	if (out.reason == SB_TRUNCATED)
		force_sig_fault(SIGBUS, BUS_ADRERR, addr);
	else
		force_sig_fault(SIGSEGV, out.reason == SB_UNMAPPED ? SEGV_MAPERR : SEGV_ACCERR, addr);
}

/* IRQs are masked on both sides. A charge, page read or allocation may
 * schedule or queue a signal. Keep the original frame for the Linux work
 * loop until we know the candidate is the very next userspace operation. */
bool sb_user_return(struct pt_regs *regs)
{
	struct pt_regs next = *regs;
	struct sb_cache *d;
	struct sb_outcome out;

	local_irq_enable();
	if (!owner.cache && !prepare(regs->ip)) {
		local_irq_disable();
		return false;
	}
	d = owner.cache;
	out = sb_dispatch(d->state, &d->io, d->control, &next);
	switch (out.reason) {
	case SB_READY:
	case SB_RETRY:
		break;
	case SB_UNMAPPED:
	case SB_INACCESSIBLE:
	case SB_DENIED:
	case SB_TRUNCATED:
	case SB_TOO_LONG:
		fetch_fault(regs, out);
		break;
	case SB_UNSUPPORTED:
		failed(out.address, "unsupported instruction (first bytes, little endian)", out.bytes);
	case SB_ALLOCATION:
		failed(out.address, "cache page", ENOMEM);
	default:
		failed(out.address, "invalid translation", out.bytes);
	}
	local_irq_disable();
	if (out.reason != SB_READY || read_thread_flags() & EXIT_TO_USER_MODE_WORK)
		return false;
	regs->ip = next.ip;
	regs->cx = next.cx;
	return true;
}
