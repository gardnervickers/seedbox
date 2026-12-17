// SPDX-License-Identifier: GPL-2.0
/* Per-task mappings and publication for the AArch64 PV experiment.
 * A task enters Linux with exactly one live set of rows. It cannot replace
 * them until its own dispatcher has left the entire arena. */
#include <linux/file.h>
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

/* The task state is opaque, zero-initialized and owned exclusively by
 * this thread. Linux lends Rust only private copies of writable EL0 data. */
struct sb_runtime;

struct sb_config {
	u32 capacity, length;
};

struct sb_mapping {
	u64 generation, start_code, end_code;
	u8 present, executable, readable, writable, shared, special;
	u8 revoked, vdso, exec_file, denied_writes, hsm;
};

struct sb_return {
	u64 switches, generation, epoch, reservation;
	u32 credits, revoked;
};

struct sb_activation {
	u64 epoch;
	u32 remaining, dispatch;
};

struct sb_failure {
	u64 pc;
	u32 word, reason;
};

struct sb_restored {
	u64 pc;
	u32 credits;
	u8 remaining, clear_epoch;
};

struct sb_stats {
	u64 values[SB_STATS_BYTES / sizeof(u64)];
};

struct sb_control {
	u64 regs[31], saved_credit, pc, generation;
	u32 credits, remaining;
	u64 resumes, ctr;
	u64 address, shape, epoch, value[2];
};

struct sb_scratch {
	u64 pc, generation;
	u32 count, allowance, emitted, error;
	u32 source[SB_WORDS];
	u64 output[92];
};

enum sb_fetch {
	SB_READ, SB_HIT, SB_BUILD, SB_RETRY, SB_UNALIGNED,
	SB_UNMAPPED, SB_DENIED, SB_TRUNCATED, SB_INVALID
};
enum sb_trap { SB_APPLICATION, SB_MISS_TRAP, SB_PUBLISH_TRAP, SB_PAY_TRAP };

struct sb_pages {
	void *(*acquire)(struct sb_pages *, u32);
	const void *(*pinned)(const struct sb_pages *, u32);
	void (*clear_index)(struct sb_pages *);
	void (*sync)(struct sb_pages *, u32, u32);
	void (*release)(struct sb_pages *, u32, u32);
};

static_assert(PAGE_SIZE == 4096);
static_assert(sizeof(struct user_pt_regs) == 272);
static_assert(offsetof(struct user_pt_regs, pc) == 256);
static_assert(sizeof(struct sb_mapping) == 40);
static_assert(sizeof(struct sb_return) == 40);
static_assert(sizeof(struct sb_activation) == 16);
static_assert(sizeof(struct sb_failure) == 16);
static_assert(sizeof(struct sb_restored) == 16);
static_assert(sizeof(struct sb_scratch) == SB_BLOCK_BYTES);
static_assert(offsetof(struct sb_scratch, source) == 32);
static_assert(offsetof(struct sb_control, credits) == SB_CREDITS);
static_assert(offsetof(struct sb_control, remaining) == SB_REMAINING);
static_assert(offsetof(struct sb_control, resumes) == SB_RESUMES);
static_assert(offsetof(struct sb_control, epoch) == 312);
static_assert(offsetof(struct sb_control, value) == 320);
static_assert(sizeof(struct sb_control) == 336);
static_assert(sizeof(struct sb_control) <= SB_OUTPUT);
static_assert(SB_OUTPUT + sizeof(struct sb_scratch) <= PAGE_SIZE);

extern struct sb_config sb_configure(u64, u64, u64);
extern size_t sb_runtime_size(void);
extern void sb_init(struct sb_runtime *, u64, struct sb_config, u32);
extern const struct sb_stats *sb_snapshot(struct sb_runtime *, u32, u32, u32, u64);
extern enum sb_fetch sb_fetch(struct sb_runtime *, struct sb_scratch *, u64, struct sb_mapping);
extern enum sb_fetch sb_fetched(struct sb_runtime *, struct sb_pages *, const struct sb_scratch *,
				int, u64, u64);
extern struct sb_failure sb_publish(struct sb_runtime *, struct sb_pages *, u64, u32,
				    const struct sb_scratch *, u64, u64);
extern bool sb_interrupted(struct sb_runtime *, struct user_pt_regs *);
extern struct sb_restored sb_restore(struct sb_runtime *, const struct sb_pages *,
				     struct user_pt_regs *, struct sb_control);
extern struct sb_activation sb_resume(struct sb_runtime *, struct sb_pages *,
				      struct user_pt_regs *, struct sb_return);
extern u32 sb_syscall(struct sb_runtime *, struct user_pt_regs *, u64, u64, u64);
extern void sb_transfer(struct sb_runtime *);
extern enum sb_trap sb_trap(struct sb_runtime *, const struct user_pt_regs *, u32);
extern u32 sb_paid(struct sb_runtime *);

struct sb_dynamic {
	unsigned long base, length;
	struct file *store;
	struct page *control_page;
	struct sb_control *control;
	struct sb_runtime *state;
	struct sb_pages io;
	unsigned int pinned;
	struct page *pages[];
};

#define owner (current->thread.boundary)
#define SB_INDEX_PAGES ((SB_ARENA - SB_INDEX) / PAGE_SIZE)
extern u64 *seedbox_exclusive_epoch;

static unsigned long switches(void)
{
	return current->nvcsw + current->nivcsw;
}

long sb_arm_dynamic(unsigned long period, unsigned long text,
		    unsigned long size, unsigned long capacity)
{
	struct file *file;
	unsigned long offset;
	int err = 0;
	struct sb_config config = sb_configure(period, size, capacity);

	if (!config.capacity || !access_ok((void __user *)text, size))
		return -EINVAL;
	if (owner.runtime || owner.map.count)
		return -EBUSY;
	file = shmem_file_setup("pv-translator", PAGE_ALIGN(size), VM_NORESERVE);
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
	owner.runtime = file;
	owner.period = period;
	owner.capacity = config.capacity;
	owner.cache_length = config.length;
	return 0;
}

void sb_dynamic_fork(struct task_struct *child)
{
	/* arch_dup_task_struct cleared the shallow copies. The child maps
	 * a private cache using its actual Linux stack, TLS and return PC. */
	if (owner.runtime)
		child->thread.boundary.runtime = get_file(owner.runtime);
}

void sb_dynamic_drop(struct task_struct *tsk)
{
	if (tsk->thread.boundary.runtime)
		fput(tsk->thread.boundary.runtime);
}

static void destroy(struct sb_dynamic *d)
{
	unsigned int i;

	if (d->base) {
		struct mm_struct *mm = current->mm;
		struct vm_area_struct *vma;
		VMA_ITERATOR(vmi, mm, d->base);

		mmap_write_lock(mm);
		for_each_vma_range(vmi, vma, d->base + d->length)
			if (vma->vm_file == d->store || vma->vm_file == owner.runtime)
				vm_flags_clear(vma, VM_SEALED);
		do_munmap(mm, d->base, d->length, NULL);
		mmap_write_unlock(mm);
	}
	if (d->control_page)
		put_page(d->control_page);
	for (i = 0; i < (d->length - SB_INDEX) / PAGE_SIZE; i++)
		if (d->pages[i])
			put_page(d->pages[i]);
	if (d->store)
		fput(d->store);
	kvfree(d);
}

void sb_dynamic_release(void)
{
	struct sb_dynamic *d = owner.dynamic;

	owner.dynamic = NULL;
	if (d)
		destroy(d);
}

static int map_part(struct sb_dynamic *d, unsigned long start, unsigned long end,
		    int prot, struct file *file)
{
	unsigned long addr = vm_mmap(file, d->base + start, end - start, prot,
				     MAP_FIXED | MAP_SHARED,
				     file == d->store ? start : 0);

	return IS_ERR_VALUE(addr) ? (long)addr : 0;
}

static int setup(struct sb_dynamic *d)
{
	struct file *file;
	struct page *page;
	struct vm_area_struct *vma;
	unsigned long base, pos, limit;
	int err;

	d->length = owner.cache_length;
	file = shmem_file_setup("pv-cache", d->length, VM_NORESERVE);
	if (IS_ERR(file))
		return PTR_ERR(file);
	d->store = file;
	page = shmem_read_mapping_page(file->f_mapping, 0);
	if (IS_ERR(page))
		return PTR_ERR(page);
	d->control_page = page;
	d->control = page_address(page);
	d->control->credits = owner.period;
	d->control->ctr = arm64_ftr_reg_user_value(&arm64_ftr_reg_ctrel0) & ~BIT(29);
	set_page_dirty(page);

	/* Reserve before placing the pieces. Guard and unused runtime tail
	 * stay inaccessible. There is never a writable executable mapping. */
	base = vm_mmap(file, 0, d->length, PROT_NONE, MAP_SHARED, 0);
	if (IS_ERR_VALUE(base))
		return (long)base;
	d->base = base;
	limit = SB_RUNTIME + i_size_read(file_inode(owner.runtime));
	err = map_part(d, 0, PAGE_SIZE, PROT_READ | PROT_WRITE, file);
	if (!err)
		err = map_part(d, SB_STACK, SB_RUNTIME, PROT_READ | PROT_WRITE, file);
	if (!err)
		err = map_part(d, SB_RUNTIME, limit, PROT_READ | PROT_EXEC, owner.runtime);
	if (!err)
		err = map_part(d, SB_INDEX, SB_ARENA, PROT_READ, file);
	if (!err)
		err = map_part(d, SB_ARENA, d->length, PROT_READ | PROT_EXEC, file);
	if (err)
		return err;

	mmap_write_lock(current->mm);
	for (pos = base; pos < base + d->length; pos = vma->vm_end) {
		vma = vma_lookup(current->mm, pos);
		if (!vma || (vma->vm_file != file && vma->vm_file != owner.runtime)) {
			err = -EINVAL;
			break;
		}
		vm_flags_set(vma, VM_DONTCOPY | VM_DONTDUMP | VM_DONTEXPAND | VM_SEALED);
	}
	mmap_write_unlock(current->mm);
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
static const void *pinned_page(const struct sb_pages *io, u32 off)
{
	const struct sb_dynamic *d = container_of_const(io, struct sb_dynamic, io);
	struct page *page;

	if (off < SB_INDEX || off >= d->length)
		return NULL;
	page = d->pages[(off - SB_INDEX) / PAGE_SIZE];
	return page ? page_address(page) : NULL;
}

static void *acquire_page(struct sb_pages *io, u32 off)
{
	struct sb_dynamic *d = container_of(io, struct sb_dynamic, io);
	struct page **slot;
	struct page *page;

	if (off < SB_INDEX || off >= d->length)
		failed(d->control->pc, "invalid cache offset", off);
	slot = &d->pages[(off - SB_INDEX) / PAGE_SIZE];
	page = *slot;
	if (!page) {
		page = shmem_read_mapping_page(d->store->f_mapping, off / PAGE_SIZE);
		if (IS_ERR(page))
			failed(d->control->pc, "cache page", -PTR_ERR(page));
		set_page_dirty(page);
		*slot = page;
		d->pinned++;
	}
	return page_address(page);
}

static void clear_index(struct sb_pages *io)
{
	struct sb_dynamic *d = container_of(io, struct sb_dynamic, io);
	unsigned int i;

	for (i = 0; i < SB_INDEX_PAGES; i++)
		if (d->pages[i])
			clear_highpage(d->pages[i]);
}

static void sync_code(struct sb_pages *io, u32 off, u32 len)
{
	unsigned long addr = (unsigned long)acquire_page(io, off) + offset_in_page(off);

	sync_icache_aliases(addr, addr + len);
}

static void release_head(struct sb_pages *io, u32 off, u32 value)
{
	u32 *head = acquire_page(io, off) + offset_in_page(off);

	smp_store_release(head, value);
}

/* Called before return work, with IRQs enabled, on the first successful
 * exec and the first return in a child. An uncommitted exec keeps its cache. */
void sb_dynamic_prepare(void)
{
	struct sb_dynamic *d;
	unsigned int n = (owner.cache_length - SB_INDEX) / PAGE_SIZE;
	int err;

	d = kvzalloc(size_add(struct_size(d, pages, n), sb_runtime_size()), GFP_KERNEL_ACCOUNT);
	if (!d)
		failed(0, "task allocation", ENOMEM);
	err = setup(d);
	if (err) {
		destroy(d);
		failed(0, "task mapping", -err);
	}
	/* The opaque state follows the naturally aligned page pointer array. */
	d->state = (void *)(d->pages + n);
	d->io = (struct sb_pages) { acquire_page, pinned_page, clear_index, sync_code, release_head };
	sb_init(d->state, d->base, (struct sb_config) { owner.capacity, d->length }, owner.period);
	owner.dynamic = d;
}

long sb_dynamic_stats(unsigned long out, unsigned long size)
{
	struct sb_dynamic *d = owner.dynamic;
	const struct sb_stats *stats;

	if (!d || size != sizeof(*stats))
		return -EINVAL;
	stats = sb_snapshot(d->state, d->pinned, owner.period, d->control->credits,
			    d->control->resumes);
	return copy_to_user((void __user *)out, stats, size) ? -EFAULT : 0;
}

static struct sb_scratch *scratch(struct sb_dynamic *d)
{
	return page_address(d->control_page) + SB_OUTPUT;
}

/* Only Linux interprets VMAs and file ownership. The policy checks the
 * supplied facts before any force-read, including execute-only pages. */
static struct sb_mapping mapping(struct mm_struct *mm, unsigned long pc)
{
	struct vm_area_struct *vma = vma_lookup(mm, pc);
	struct sb_mapping m = {};
	struct file *file;

	if (!vma)
		return m;
	m.present = 1;
	m.generation = mm->sb_generation;
	m.start_code = mm->start_code;
	m.end_code = mm->end_code;
	m.executable = !!(vma->vm_flags & VM_EXEC);
	m.readable = !!(vma->vm_flags & VM_READ);
	m.writable = !!(vma->vm_flags & VM_WRITE);
	m.shared = !!(vma->vm_flags & VM_SHARED);
	m.special = !!(vma->vm_flags & (VM_IO | VM_PFNMAP));
	m.revoked = READ_ONCE(mm->sb_text_changed);
	m.vdso = sb_vdso_text(vma);
	file = vma->vm_file;
	if (file) {
		m.exec_file = file == rcu_access_pointer(mm->exe_file);
		m.denied_writes = atomic_read(&file_inode(file)->i_writecount) < 0;
		m.hsm = !!FMODE_FSNOTIFY_HSM(file->f_mode);
	}
	return m;
}

static void miss(struct sb_dynamic *d, unsigned long pc)
{
	struct mm_struct *mm = current->mm;
	struct sb_scratch work = {};
	enum sb_fetch fetch;
	int copied;

	mmap_read_lock(mm);
	fetch = sb_fetch(d->state, &work, pc, mapping(mm, pc));
	mmap_read_unlock(mm);
	if (fetch == SB_READ) {
		copied = access_process_vm(current, pc, work.source, work.count * 4, FOLL_FORCE);
		fetch = sb_fetched(d->state, &d->io, &work, copied,
				   READ_ONCE(mm->sb_generation), switches());
	}
	switch (fetch) {
	case SB_BUILD:
		*scratch(d) = work;
		return;
	case SB_HIT:
	case SB_RETRY:
		return;
	case SB_UNALIGNED:
	case SB_TRUNCATED:
		force_sig_fault(SIGBUS, fetch == SB_UNALIGNED ? BUS_ADRALN : BUS_ADRERR,
				(void __user *)pc);
		return;
	case SB_UNMAPPED:
	case SB_DENIED:
		force_sig_fault(SIGSEGV, fetch == SB_UNMAPPED ? SEGV_MAPERR : SEGV_ACCERR,
				(void __user *)pc);
		return;
	default:
		failed(pc, "invalid fetch", fetch);
	}
}

static void publish(struct sb_dynamic *d, unsigned long pc, u32 error)
{
	struct sb_scratch work = *scratch(d);
	struct sb_failure r = sb_publish(d->state, &d->io, pc, error, &work,
					 READ_ONCE(current->mm->sb_generation), switches());

	if (r.reason)
		failed(r.pc, r.reason == 1 ? "unsupported instruction" : "invalid block", r.word);
}

void sb_dynamic_transfer(void)
{
	struct sb_dynamic *d = owner.dynamic;

	if (d) {
		d->control->epoch = 0;
		sb_transfer(d->state);
	}
}

void sb_dynamic_recover(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;
	struct sb_control *c = d->control;
	struct sb_restored r;

	if (!sb_interrupted(d->state, &regs->user_regs))
		return;
	r = sb_restore(d->state, &d->io, &regs->user_regs, *c);
	c->credits = r.credits;
	if (r.clear_epoch)
		c->epoch = 0;
}

void sb_dynamic_return(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;
	struct sb_control *c = d->control;
	struct sb_return info = {
		.switches = switches(),
		.generation = READ_ONCE(current->mm->sb_generation),
		.reservation = READ_ONCE(c->epoch),
		.credits = READ_ONCE(c->credits),
		.revoked = READ_ONCE(current->mm->sb_text_changed),
	};
	struct sb_activation a;
	u64 borrowed[3], pc = regs->pc;

	if (info.reservation)
		info.epoch = READ_ONCE(*seedbox_exclusive_epoch);
	memcpy(borrowed, regs->regs + 16, sizeof(borrowed));
	a = sb_resume(d->state, &d->io, &regs->user_regs, info);
	c->generation = info.generation;
	c->epoch = a.epoch;
	if (a.dispatch) {
		memcpy(c->regs + 16, borrowed, sizeof(borrowed));
		c->remaining = a.remaining;
		c->pc = pc;
	}
}

void sb_dynamic_syscall(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;
	struct sb_control *c = d->control;
	u32 credits = sb_syscall(d->state, &regs->user_regs, c->regs[16], c->regs[17], c->regs[18]);

	if (!credits)
		failed(regs->pc, "invalid syscall gate", 0);
	c->credits = credits;
}

bool sb_dynamic_break(struct pt_regs *regs, unsigned long esr)
{
	struct sb_dynamic *d = owner.dynamic;
	enum sb_trap trap = sb_trap(d->state, &regs->user_regs, esr_brk_comment(esr));
	u32 error = regs->regs[0];

	if (trap == SB_APPLICATION)
		return false;
	sb_dynamic_recover(regs);
	if (trap == SB_PUBLISH_TRAP)
		publish(d, regs->pc, error);
	else if (trap == SB_MISS_TRAP)
		miss(d, regs->pc);
	else {
		sb_boundary_charge(regs);
		d->control->credits = sb_paid(d->state);
	}
	return true;
}
