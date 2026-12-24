// SPDX-License-Identifier: GPL-2.0
/* Per-mm_struct mappings and publication for the AArch64 PV experiment.
 * Every thread of one address space shares the cache, its arena and its
 * control page; each keeps its own execution state and page descriptor.
 * A thread enters Linux with exactly one live set of rows. It cannot
 * replace them until its own dispatcher has left the entire arena. */
#include <linux/file.h>
#include <linux/irqflags.h>
#include <linux/mm.h>
#include <linux/mman.h>
#include <linux/sched/signal.h>
#include <linux/shmem_fs.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <asm/boundary.h>
#include <asm/cacheflush.h>
#include <asm/cpufeature.h>
#include <asm/esr.h>
#include <asm/ptrace.h>
#include "sb_text.h"

/* Process-wide (mm_struct) cache state and per-thread execution state are
 * opaque, zero-initialized Rust structs. Only the final masked return borrows
 * the pinned control page on the sole guest CPU. */
struct sb_shared;
struct sb_thread;

struct sb_region {
	u32 offset, length, protection, image;
};

struct sb_observation {
	u64 switches, generation, epoch, text_generation;
};

enum sb_reason {
	SB_HANDLED, SB_APPLICATION, SB_UNALIGNED, SB_UNMAPPED, SB_DENIED,
	SB_TRUNCATED, SB_INVALID_FETCH, SB_UNSUPPORTED, SB_INVALID_BLOCK, SB_COMPILER_FAULT,
	SB_UNDEFINED_WORD, SB_INVALID_WINDOW, SB_OUT_OF_RANGE, SB_OVERFLOW,
	SB_UNPREDICTABLE, SB_SYSTEM_REGISTER, SB_UNMODELLED_ATOMIC, SB_UNMODELLED_MEMORY
};

struct sb_outcome {
	u64 pc;
	u32 word;
	enum sb_reason reason;
};

struct sb_stats {
	u64 values[SB_STATS_BYTES / sizeof(u64)];
};

struct sb_location {
	u32 slot, file_page, within;
};

struct sb_guest {
	struct sb_mm_cache *context;
	u32 length, slots;
	void *control;
};

/* Direct calls from the freestanding Rust adapter. */
const void *sb_linux_pinned(const struct sb_guest *, struct sb_location);
void *sb_linux_page(struct sb_guest *, struct sb_location, bool);
void sb_linux_clear_index(struct sb_guest *, u32);
void sb_linux_sync(const u8 *, size_t);
int sb_linux_read(u64, u32 *, u32);
struct sb_observation sb_linux_observe(void);
void sb_linux_observe_block(u64, u64, u32, u32);

static_assert(PAGE_SIZE == 4096);
static_assert(PROT_READ == 1 && PROT_WRITE == 2 && PROT_EXEC == 4);
static_assert(sizeof(struct sb_location) == 12);
static_assert(offsetof(struct sb_location, file_page) == 4);
static_assert(offsetof(struct sb_location, within) == 8);
static_assert(sizeof(struct sb_guest) == 24);
static_assert(offsetof(struct sb_guest, length) == 8);
static_assert(offsetof(struct sb_guest, slots) == 12);
static_assert(offsetof(struct sb_guest, control) == 16);
static_assert(sizeof(struct sb_config) == 20);
static_assert(offsetof(struct sb_config, pages) == 16);
static_assert(sizeof(struct sb_region) == 16);
static_assert(offsetof(struct sb_region, image) == 12);
static_assert(sizeof(struct user_pt_regs) == 272);
static_assert(offsetof(struct user_pt_regs, pc) == 256);
static_assert(sizeof(struct sb_observation) == 32);
static_assert(offsetof(struct sb_observation, text_generation) == 24);
static_assert(sizeof(struct sb_outcome) == 16);
static_assert(offsetof(struct sb_outcome, word) == 8);
static_assert(offsetof(struct sb_outcome, reason) == 12);
/* Rust's Reason is repr(u32) in this order; the host test pins its end. */
static_assert(SB_UNDEFINED_WORD == 10);
static_assert(SB_UNMODELLED_MEMORY == 17);

extern struct sb_config sb_configure(u64, u64, u64);
extern struct sb_region sb_region(struct sb_config, u32);
extern size_t sb_shared_size(void);
extern size_t sb_thread_size(void);
extern void sb_shared_init(struct sb_shared *, u64, struct sb_config, u64, struct sb_guest *);
extern void sb_thread_init(struct sb_thread *, struct sb_config);
extern const struct sb_stats *sb_snapshot(struct sb_thread *, const struct sb_shared *,
					  const struct sb_guest *, u32);
extern void sb_fault(struct sb_thread *, const struct sb_shared *, u64);
extern void sb_transfer(struct sb_thread *, struct sb_guest *);
extern struct sb_outcome sb_break(struct sb_thread *, struct sb_shared *,
				  struct sb_guest *, struct user_pt_regs *, u32);

struct sb_mm_cache {
	struct sb_shared *shared;
	struct sb_guest io;
	unsigned long base;
	struct mm_struct *mm;
	struct file *store;
	struct file *runtime;
	struct page *control_page;
	unsigned int users;
	unsigned int pinned;
	int page_error;
	struct page *pages[];
};

/* Each thread keeps its own descriptor of the shared storage, so no two
 * threads lend Rust the same object across a call that can sleep. */
struct sb_dynamic {
	struct sb_thread *thread;
	struct sb_mm_cache *shared;
	struct sb_guest io;
};

/* Rust's MmCache and Dynamic contain only the initialized prefixes. */
static_assert(offsetof(struct sb_mm_cache, shared) == 0);
static_assert(offsetof(struct sb_mm_cache, io) == 8);
static_assert(offsetof(struct sb_mm_cache, base) == 32);
static_assert(offsetof(struct sb_dynamic, thread) == 0);
static_assert(offsetof(struct sb_dynamic, shared) == 8);
static_assert(offsetof(struct sb_dynamic, io) == 16);
static_assert(sizeof(struct sb_dynamic) == 40);

/* Prefixed: a bare `owner` collides with the field CONFIG_DEBUG_SPINLOCK
 * adds to raw_spinlock_t, which any ratelimited printk in this file
 * initializes. */
#define sb_owner (current->thread.boundary)
extern u64 *seedbox_exclusive_epoch;

long sb_arm_dynamic(unsigned long period, unsigned long text,
		    unsigned long size, unsigned long capacity)
{
	struct file *file;
	unsigned long offset;
	int err = 0;
	struct sb_config config = sb_configure(period, size, capacity);

	if (!config.capacity || !access_ok((void __user *)text, size))
		return -EINVAL;
	if (sb_owner.runtime || sb_owner.probe.map.count)
		return -EBUSY;
	file = shmem_file_setup("pv-translator", config.image_span, VM_NORESERVE);
	if (IS_ERR(file))
		return PTR_ERR(file);
	for (offset = 0; offset < size; offset += PAGE_SIZE) {
		struct page *page = shmem_read_mapping_page(file->f_mapping,
							   offset / PAGE_SIZE);
		unsigned long n = min(size - offset, PAGE_SIZE);

		if (IS_ERR(page)) {
			err = PTR_ERR(page);
			break;
		}
		if (copy_from_user(page_address(page), (void __user *)(text + offset), n))
			err = -EFAULT;
		flush_dcache_page(page);
		set_page_dirty(page);
		put_page(page);
		if (err)
			break;
	}
	if (err) {
		fput(file);
		return err;
	}
	sb_owner.runtime = file;
	sb_owner.config = config;
	return 0;
}

void sb_dynamic_drop(struct task_struct *tsk)
{
	if (tsk->thread.boundary.runtime)
		fput(tsk->thread.boundary.runtime);
}

static void destroy(struct sb_mm_cache *mc)
{
	unsigned int i;

	if (mc->base) {
		struct mm_struct *mm = mc->mm;
		struct vm_area_struct *vma;
		VMA_ITERATOR(vmi, mm, mc->base);

		mmap_write_lock(mm);
		for_each_vma_range(vmi, vma, mc->base + mc->io.length)
			if (vma->vm_file == mc->store || vma->vm_file == mc->runtime)
				vm_flags_clear(vma, VM_SEALED);
		do_munmap(mm, mc->base, mc->io.length, NULL);
		mmap_write_unlock(mm);
	}
	if (mc->control_page)
		put_page(mc->control_page);
	for (i = 0; i < mc->io.slots; i++)
		if (mc->pages[i])
			put_page(mc->pages[i]);
	if (mc->store)
		fput(mc->store);
	if (mc->runtime)
		fput(mc->runtime);
	kvfree(mc);
}

void sb_dynamic_release(struct mm_struct *mm)
{
	struct sb_dynamic *d = sb_owner.dynamic;

	sb_owner.dynamic = NULL;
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
	unsigned long base, populate = 0, image_off = 0;
	unsigned int i;
	int err = 0;

	mc->runtime = get_file(sb_owner.runtime);
	file = shmem_file_setup("pv-cache", mc->io.length, VM_NORESERVE);
	if (IS_ERR(file))
		return PTR_ERR(file);
	mc->store = file;
	page = shmem_read_mapping_page(file->f_mapping, 0);
	if (IS_ERR(page))
		return PTR_ERR(page);
	mc->control_page = page;
	mc->io.control = page_address(page);
	set_page_dirty(page);

	/* Reserve before placing the pieces. Guard and unused runtime tail
	 * stay inaccessible. There is never a writable executable mapping. */
	if (mmap_write_lock_killable(mm))
		return -EINTR;
	base = do_mmap(file, 0, mc->io.length, PROT_NONE, MAP_SHARED, 0, 0,
		       &populate, NULL);
	if (IS_ERR_VALUE(base)) {
		err = (long)base;
		goto unlock;
	}
	mc->base = base;
	for (i = 0; ; i++) {
		struct sb_region r = sb_region(sb_owner.config, i);
		unsigned long addr;

		if (!r.length)
			break;
		if (r.image)
			image_off = r.offset;
		addr = do_mmap(r.image ? mc->runtime : file, base + r.offset,
			       r.length, r.protection, MAP_FIXED | MAP_SHARED, 0,
			       r.image ? 0 : (r.offset >> PAGE_SHIFT),
			       &populate, NULL);
		if (IS_ERR_VALUE(addr)) {
			err = (long)addr;
			goto unlock;
		}
	}
	{
		VMA_ITERATOR(vmi, mm, base);
		unsigned long pos = base;

		for_each_vma_range(vmi, vma, base + mc->io.length) {
			if (vma->vm_start != pos ||
			    (vma->vm_file != file && vma->vm_file != mc->runtime)) {
				err = -EINVAL;
				break;
			}
			if (!(vma->vm_flags & VM_EXEC))
				vm_flags_clear(vma, VM_MAYEXEC);
			if (!(vma->vm_flags & VM_WRITE))
				vm_flags_clear(vma, VM_MAYWRITE);
			vm_flags_set(vma, VM_DONTCOPY | VM_DONTDUMP | VM_DONTEXPAND | VM_SEALED);
			pos = vma->vm_end;
		}
		if (!err && pos != base + mc->io.length)
			err = -EINVAL;
	}
unlock:
	mmap_write_unlock(mm);
	if (!err) {
		__mm_populate(base, PAGE_SIZE, 0);
		if (image_off)
			__mm_populate(base + image_off, PAGE_SIZE, 0);
	}
	return err;
}

static __noreturn void failed(unsigned long pc, const char *reason, unsigned int word)
{
	pr_err("pv-translator: task %d (%s) at %#lx: %s (%#x)\n",
	       current->pid, current->comm, pc, reason, word);
	do_group_exit(125 << 8);
}

/* The arena is mapped read/execute and the index read-only. During a
 * call into Rust this stopped task is the only writer. Never allocate a
 * page on recovery, which can run with IRQs masked. */
const void *sb_linux_pinned(const struct sb_guest *io, struct sb_location at)
{
	const struct sb_mm_cache *mc = io->context;
	struct page *page = at.slot < io->slots ? mc->pages[at.slot] : NULL;

	return page ? page_address(page) : NULL;
}

void *sb_linux_page(struct sb_guest *io, struct sb_location at, bool allocate)
{
	struct sb_mm_cache *mc = io->context;
	struct page *page;

	if (at.slot >= io->slots)
		return NULL;
	page = mc->pages[at.slot];
	if (!page && allocate) {
		struct page *fresh = shmem_read_mapping_page(mc->store->f_mapping,
							    at.file_page);

		if (IS_ERR(fresh)) {
			mc->page_error = -PTR_ERR(fresh);
			return NULL;
		}
		/* The lookup takes a reference and can sleep, so a sibling
		 * thread of this mm_struct may have pinned the same slot
		 * meanwhile. Teardown drops one reference per slot. */
		page = mc->pages[at.slot];
		if (page) {
			put_page(fresh);
		} else {
			set_page_dirty(fresh);
			page = fresh;
			mc->pages[at.slot] = page;
			mc->pinned++;
		}
	}
	return page ? page_address(page) : NULL;
}

void sb_linux_clear_index(struct sb_guest *io, u32 count)
{
	struct sb_mm_cache *mc = io->context;
	unsigned int i;

	for (i = 0; i < min(count, io->slots); i++)
		if (mc->pages[i])
			clear_highpage(mc->pages[i]);
}

void sb_linux_sync(const u8 *start, size_t len)
{
	sync_icache_aliases((unsigned long)start, (unsigned long)start + len);
}

int sb_linux_read(u64 pc, u32 *source, u32 count)
{
	size_t bytes = count * sizeof(*source);

	if (count > SB_WORDS)
		return -EINVAL;
	if (!copy_from_user(source, (const void __user *)pc, bytes))
		return bytes;
	return access_process_vm(current, pc, source, bytes, FOLL_FORCE);
}

#define SB_HVC_COV_BLOCK 0x86005b01ULL

void sb_linux_observe_block(u64 module_hash, u64 file_offset, u32 flags, u32 count)
{
	register u64 x0 asm("x0") = SB_HVC_COV_BLOCK;
	register u64 x1 asm("x1") = module_hash;
	register u64 x2 asm("x2") = file_offset;
	register u64 x3 asm("x3") = ((u64)flags) | ((u64)count << 32);

	asm volatile("hvc #0"
		     :
		     : "r"(x0), "r"(x1), "r"(x2), "r"(x3)
		     : "memory");
}

struct sb_observation sb_linux_observe(void)
{
	return (struct sb_observation) {
		.switches = current->nvcsw + current->nivcsw,
		.generation = READ_ONCE(current->mm->sb_generation),
		.epoch = seedbox_exclusive_epoch ? READ_ONCE(*seedbox_exclusive_epoch) : 0,
		.text_generation = sb_text_generation(),
	};
}

/* Called before return work, with IRQs enabled, on the first successful
 * exec and the first return in a child. Sibling threads sharing an mm_struct
 * reuse the process-wide translation cache without remapping or recompiling. */
void sb_dynamic_prepare(void)
{
	struct mm_struct *mm = current->mm;
	struct sb_mm_cache *mc;
	struct sb_dynamic *d;
	unsigned int n = sb_owner.config.pages;
	int err;

	/* Pending work runs immediately after setup. Let Linux finish a
	 * dying child, including a kill while waiting for mmap_lock. */
	if (fatal_signal_pending(current))
		return;
	d = kvzalloc(sizeof(*d) + sb_thread_size(), GFP_KERNEL_ACCOUNT);
	if (!d)
		failed(0, "task allocation", ENOMEM);
	d->thread = (void *)(d + 1);

	mc = mm->sb_cache;
	if (!mc) {
		mc = kvzalloc(size_add(struct_size(mc, pages, n), sb_shared_size()),
			      GFP_KERNEL_ACCOUNT);
		if (!mc) {
			kvfree(d);
			failed(0, "cache allocation", ENOMEM);
		}
		mc->mm = mm;
		mc->io = (struct sb_guest) { mc, sb_owner.config.length, n };
		err = setup(mc);
		if (err) {
			destroy(mc);
			kvfree(d);
			if (err == -EINTR && fatal_signal_pending(current))
				return;
			failed(0, "task mapping", -err);
		}
		/* The opaque shared state follows the naturally aligned page pointer array. */
		mc->shared = (void *)(mc->pages + n);
		sb_shared_init(mc->shared, mc->base, sb_owner.config,
			       arm64_ftr_reg_user_value(&arm64_ftr_reg_ctrel0), &mc->io);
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
	sb_thread_init(d->thread, sb_owner.config);
	sb_owner.dynamic = d;
}

long sb_dynamic_stats(unsigned long out, unsigned long size)
{
	struct sb_dynamic *d = sb_owner.dynamic;
	const struct sb_stats *stats;

	if (!d || size != sizeof(*stats))
		return -EINVAL;
	stats = sb_snapshot(d->thread, d->shared->shared, &d->io, d->shared->pinned);
	return copy_to_user((void __user *)out, stats, size) ? -EFAULT : 0;
}

void sb_dynamic_transfer(void)
{
	struct sb_dynamic *d = sb_owner.dynamic;

	if (d)
		sb_transfer(d->thread, &d->io);
}

void sb_dynamic_abort(struct pt_regs *regs, unsigned long address)
{
	struct sb_dynamic *d = sb_owner.dynamic;
	unsigned long flags;

	if (!d)
		return;
	local_irq_save(flags);
	sb_fault(d->thread, d->shared->shared, address);
	sb_boundary_recover(d, &sb_owner.probe, &regs->user_regs);
	local_irq_restore(flags);
}

void sb_bad_syscall(unsigned long pc)
{
	if (sb_owner.dynamic)
		failed(pc, "invalid syscall gate", 0);
	do_exit(125 << 8);
}

bool sb_dynamic_break(struct pt_regs *regs, unsigned long esr)
{
	struct sb_dynamic *d = sb_owner.dynamic;
	struct sb_mm_cache *mc = d->shared;
	struct sb_outcome r = sb_break(d->thread, mc->shared, &d->io,
				       &regs->user_regs, esr_brk_comment(esr));
	void __user *addr = (void __user *)r.pc;

	if (mc->page_error)
		failed(regs->pc, "cache page", mc->page_error);
	switch (r.reason) {
	case SB_APPLICATION:
		return false;
	case SB_HANDLED:
		return true;
	case SB_TRUNCATED:
		/* Match the fault address saved by a hardware instruction abort. */
		current->thread.fault_address = r.pc;
		force_sig_fault(SIGBUS, BUS_ADRERR, addr);
		return true;
	case SB_UNALIGNED:
		force_sig_fault(SIGBUS, BUS_ADRALN, addr);
		return true;
	case SB_UNMAPPED:
	case SB_DENIED:
		current->thread.fault_address = r.pc;
		force_sig_fault(SIGSEGV, r.reason == SB_UNMAPPED ? SEGV_MAPERR : SEGV_ACCERR, addr);
		return true;
	case SB_UNDEFINED_WORD:
		/* Not a refusal: the guest reproduces the undefined instruction and
		 * the application takes its own SIGILL. Warn so a decoder that
		 * mistakes a live encoding for an undefined one leaves a trail.
		 * printk's limiter is per call site, so a task that publishes many
		 * such blocks can silence another task's first one; the statistics
		 * counter, not this line, is the complete record. */
		pr_warn_ratelimited("pv-undefined: task %d (%s) at %#lx: %#x\n",
				    current->pid, current->comm, (unsigned long)r.pc,
				    r.word);
		return true;
	case SB_UNSUPPORTED:
		failed(r.pc, "unmodelled instruction", r.word);
	case SB_UNPREDICTABLE:
		failed(r.pc, "unpredictable instruction", r.word);
	case SB_SYSTEM_REGISTER:
		failed(r.pc, "unmodelled system instruction", r.word);
	case SB_UNMODELLED_ATOMIC:
		failed(r.pc, "unmodelled atomic instruction", r.word);
	case SB_UNMODELLED_MEMORY:
		failed(r.pc, "unmodelled load/store instruction", r.word);
	case SB_OVERFLOW:
		failed(r.pc, "logical address overflow", r.word);
	case SB_OUT_OF_RANGE:
		failed(r.pc, "arena out of branch range", r.word);
	case SB_INVALID_WINDOW:
		failed(r.pc, "invalid compiler window", r.word);
	case SB_COMPILER_FAULT:
		failed(r.pc, "compiler trap", r.word);
	case SB_INVALID_BLOCK:
		failed(r.pc, "invalid block", r.word);
	default:
		failed(r.pc, "invalid fetch", r.word);
	}
}
