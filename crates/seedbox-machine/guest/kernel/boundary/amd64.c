// SPDX-License-Identifier: GPL-2.0
/* Linux lends the stopped task, its architectural frame and resident pages
 * to the Rust translator. This guest has a single CPU and no kernel preemption.
 * Sibling threads sharing an mm_struct reuse one translation cache; each
 * thread retains private credits, entropy and recovery state. */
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
/* Prefixed: a bare `owner` collides with the field CONFIG_DEBUG_SPINLOCK
 * adds to raw_spinlock_t, which any ratelimited printk in this file
 * initializes. */
#define sb_owner (current->thread.sb)

struct sb_shared;
struct sb_thread;
struct sb_slot;
struct sb_control;

struct sb_guest {
	struct sb_mm_cache *context;
};

struct sb_stats {
	u64 fields[SB_AMD64_STATS_BYTES / sizeof(u64)];
};

struct sb_stamp {
	u64 switches, text, generation;
};

enum sb_reason {
	SB_READY, SB_RETRY, SB_UNMAPPED, SB_INACCESSIBLE, SB_DENIED, SB_TRUNCATED,
	SB_TOO_LONG, SB_UNSUPPORTED, SB_INVALID, SB_ALLOCATION, SB_PROTECTION
};

struct sb_outcome {
	u64 address;
	enum sb_reason reason;
	u32 bytes;
};

struct sb_mm_cache {
	struct sb_guest io;
	struct sb_shared *shared;
	struct sb_control *control;
	struct mm_struct *mm;
	struct file *store;
	unsigned long base;
	struct page *control_page;
	unsigned long users;
	struct page *pages[SB_PAGES];
};

/* Each thread keeps its own descriptor of the shared storage, so no two
 * threads lend Rust the same object across a call that can sleep. */
struct sb_dynamic {
	struct sb_thread *thread;
	struct sb_mm_cache *shared;
	struct sb_guest io;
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
static_assert(sizeof(struct sb_mm_cache) % 8 == 0);
static_assert(sizeof(struct sb_dynamic) % 8 == 0);

extern size_t sb_shared_size(void);
extern size_t sb_thread_size(void);
extern void sb_shared_init(struct sb_shared *, u64, u16);
extern void sb_thread_init(struct sb_thread *, u32, u64);
extern const struct sb_stats *sb_snapshot(struct sb_thread *, const struct sb_shared *);
extern void sb_transfer(struct sb_thread *);
extern struct sb_outcome sb_dispatch(struct sb_thread *, struct sb_shared *,
				     struct sb_guest *, struct sb_control *,
				     struct pt_regs *);
extern int sb_recover(struct sb_thread *, const struct sb_shared *,
		      const struct sb_guest *, const struct sb_control *,
		      struct pt_regs *, unsigned int);

const struct sb_slot *sb_pinned(const struct sb_guest *, u16);
struct sb_slot *sb_allocate(struct sb_guest *, u16);
struct sb_stamp sb_observe(void);
bool sb_read_code(u64, u8 *, size_t);

long sb_arm_amd64(unsigned long period, unsigned long capacity, unsigned long reserved)
{
	if (!period || period > U32_MAX || capacity > SB_SLOTS || reserved)
		return -EINVAL;
	if (sb_owner.period)
		return -EBUSY;
	sb_owner.period = period;
	sb_owner.capacity = capacity ? capacity : SB_SLOTS;
	return 0;
}

long sb_amd64_stats(unsigned long out, unsigned long size)
{
	struct sb_dynamic *d = sb_owner.cache;
	const struct sb_stats *stats;

	if (!d || size != sizeof(*stats))
		return -EINVAL;
	stats = sb_snapshot(d->thread, d->shared->shared);
	return copy_to_user((void __user *)out, stats, size) ? -EFAULT : 0;
}

static __noreturn void failed(unsigned long ip, const char *reason, unsigned int value)
{
	pr_err("pv-translator: amd64 task %d (%s) at %#lx: %s (%#x)\n",
	       current->pid, current->comm, ip, reason, value);
	do_group_exit(125 << 8);
}

static void destroy(struct sb_mm_cache *mc)
{
	unsigned int i;

	if (mc->base) {
		struct mm_struct *mm = mc->mm;
		struct vm_area_struct *vma;
		VMA_ITERATOR(vmi, mm, mc->base);

		mmap_write_lock(mm);
		for_each_vma_range(vmi, vma, mc->base + SB_LENGTH)
			if (vma->vm_file == mc->store)
				vm_flags_clear(vma, VM_SEALED);
		do_munmap(mm, mc->base, SB_LENGTH, NULL);
		mmap_write_unlock(mm);
	}
	if (mc->control_page)
		put_page(mc->control_page);
	for (i = 0; i < SB_PAGES; ++i)
		if (mc->pages[i])
			put_page(mc->pages[i]);
	if (mc->store)
		fput(mc->store);
	kvfree(mc);
}

void sb_amd64_release(struct mm_struct *mm)
{
	struct sb_dynamic *d = sb_owner.cache;

	sb_owner.cache = NULL;
	sb_owner.active = false;
	if (!d)
		return;
	if (d->shared) {
		struct sb_mm_cache *mc = d->shared;

		if (--mc->users == 0) {
			if (mm && mm->sb_cache == mc)
				mm->sb_cache = NULL;
			destroy(mc);
		}
	}
	kvfree(d);
}

static int setup(struct sb_mm_cache *mc)
{
	struct mm_struct *mm = mc->mm;
	struct file *file;
	struct page *page;
	struct vm_area_struct *vma;
	unsigned long base, addr, populate = 0;
	int err = 0;

	file = shmem_file_setup("pv-amd64", SB_LENGTH, VM_NORESERVE);
	if (IS_ERR(file))
		return PTR_ERR(file);
	mc->store = file;
	page = shmem_read_mapping_page(file->f_mapping, 0);
	if (IS_ERR(page))
		return PTR_ERR(page);
	mc->control_page = page;
	mc->control = page_address(page);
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
	mc->base = base;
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
	struct mm_struct *mm = current->mm;
	struct sb_mm_cache *mc;
	struct sb_dynamic *d;
	int err;

	if (fatal_signal_pending(current))
		return false;
	d = kvzalloc(size_add(sizeof(*d), sb_thread_size()), GFP_KERNEL_ACCOUNT);
	if (!d)
		failed(pc, "task state", ENOMEM);
	d->thread = (void *)(d + 1);

	mc = mm->sb_cache;
	if (!mc) {
		mc = kvzalloc(size_add(sizeof(*mc), sb_shared_size()), GFP_KERNEL_ACCOUNT);
		if (!mc) {
			kvfree(d);
			failed(pc, "cache state", ENOMEM);
		}
		mc->mm = mm;
		mc->io.context = mc;
		mc->shared = (void *)(mc + 1);
		err = setup(mc);
		if (err) {
			destroy(mc);
			kvfree(d);
			if (err == -EINTR && fatal_signal_pending(current))
				return false;
			failed(pc, "cache mapping", -err);
		}
		sb_shared_init(mc->shared, mc->base, sb_owner.capacity);
		/* A sibling thread may have installed mm->sb_cache while setup() slept. */
		if (mm->sb_cache) {
			struct sb_mm_cache *existing = mm->sb_cache;

			existing->users++;
			destroy(mc);
			mc = existing;
		} else {
			mc->users = 1;
			mm->sb_cache = mc;
		}
	} else {
		mc->users++;
	}
	d->shared = mc;
	d->io = mc->io;
	sb_thread_init(d->thread, sb_owner.period, get_random_u64());
	sb_owner.cache = d;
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
	struct sb_mm_cache *mc = io->context;
	unsigned int off = id * SB_SLOT_SIZE, n = off / PAGE_SIZE;
	struct page *page;

	if (id >= SB_SLOTS)
		return NULL;
	page = mc->pages[n];
	if (!page) {
		struct page *fresh = shmem_read_mapping_page(mc->store->f_mapping, n + 1);

		if (IS_ERR(fresh))
			return NULL;
		/* The lookup takes a reference and can sleep, so a sibling
		 * thread of this mm_struct may have pinned the same page
		 * meanwhile. Teardown drops one reference per page. */
		page = mc->pages[n];
		if (page) {
			put_page(fresh);
		} else {
			set_page_dirty(fresh);
			page = fresh;
			mc->pages[n] = page;
		}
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
	if (sb_owner.cache)
		sb_transfer(sb_owner.cache->thread);
}

bool sb_user_enter(struct pt_regs *regs, unsigned int kind)
{
	struct sb_dynamic *d = sb_owner.cache;
	int consumed = sb_recover(d->thread, d->shared->shared, &d->io,
				  d->shared->control, regs, kind);

	if (unlikely(consumed < 0)) {
		local_irq_enable();
		failed(regs->ip, "invalid cache entry", kind);
	}
	return consumed;
}

/* An unsuccessful instruction fetch is attributed to the application
 * instruction, even when it was the next page that could not be read. So is
 * an IRETQ whose stack words the processor would refuse. */
static void raise_fault(struct pt_regs *regs, struct sb_outcome out)
{
	void __user *addr = (void __user *)out.address;

	regs->orig_ax = -1;
	if (out.reason == SB_TOO_LONG || out.reason == SB_PROTECTION) {
		current->thread.trap_nr = X86_TRAP_GP;
		current->thread.error_code = out.reason == SB_PROTECTION ? out.bytes : 0;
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
	struct sb_dynamic *d;
	struct sb_outcome out;

	local_irq_enable();
	if (!sb_owner.cache && !prepare(regs->ip)) {
		local_irq_disable();
		return false;
	}
	d = sb_owner.cache;
	out = sb_dispatch(d->thread, d->shared->shared, &d->io,
			  d->shared->control, &next);
	switch (out.reason) {
	case SB_READY:
	case SB_RETRY:
		break;
	case SB_UNMAPPED:
	case SB_INACCESSIBLE:
	case SB_DENIED:
	case SB_TRUNCATED:
	case SB_TOO_LONG:
	case SB_PROTECTION:
		raise_fault(regs, out);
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
