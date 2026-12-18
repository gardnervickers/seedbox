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
 * this thread. Only the final masked return borrows the pinned control page. */
struct sb_runtime;

struct sb_region {
	u32 offset, length, protection, image;
};

struct sb_mapping {
	u64 generation, start_code, end_code;
	u8 present, executable, readable, writable, shared, special;
	u8 revoked, vdso, exec_file, denied_writes, hsm;
};

struct sb_invalidation {
	bool revoke_text, advance_generation;
};

struct sb_observation {
	u64 switches, generation, epoch;
	bool revoked;
};

enum sb_reason {
	SB_HANDLED, SB_APPLICATION, SB_UNALIGNED, SB_UNMAPPED, SB_DENIED,
	SB_TRUNCATED, SB_INVALID_FETCH, SB_UNSUPPORTED, SB_INVALID_BLOCK, SB_COMPILER_FAULT
};

struct sb_outcome {
	u64 pc;
	u32 word;
	enum sb_reason reason;
};

struct sb_stats {
	u64 values[SB_STATS_BYTES / sizeof(u64)];
};

struct sb_scratch {
	u64 words[SB_BLOCK_BYTES / sizeof(u64)];
};

struct sb_location {
	u32 slot, file_page, within;
};

struct sb_guest {
	struct sb_dynamic *context;
	u32 length, slots;
	void *control;
};

/* Direct calls from the freestanding Rust adapter. */
const void *sb_linux_pinned(const struct sb_guest *, struct sb_location);
void *sb_linux_page(struct sb_guest *, struct sb_location, bool);
void sb_linux_clear_index(struct sb_guest *, u32);
void sb_linux_sync(const u8 *, size_t);
struct sb_mapping sb_linux_mapping(u64);
int sb_linux_read(u64, u32 *, u32);
struct sb_observation sb_linux_observe(void);
void sb_linux_stage(struct sb_guest *, const struct sb_scratch *);
struct sb_scratch sb_linux_compiled(const struct sb_guest *);

static_assert(PAGE_SIZE == 4096);
static_assert(PROT_READ == 1 && PROT_WRITE == 2 && PROT_EXEC == 4);
static_assert(sizeof(struct sb_location) == 12);
static_assert(sizeof(struct sb_guest) == 24);
static_assert(offsetof(struct sb_guest, control) == 16);
static_assert(sizeof(struct sb_config) == 20);
static_assert(sizeof(struct sb_region) == 16);
static_assert(sizeof(struct user_pt_regs) == 272);
static_assert(offsetof(struct user_pt_regs, pc) == 256);
static_assert(sizeof(struct sb_mapping) == 40);
static_assert(sizeof(struct sb_invalidation) == 2);
static_assert(sizeof(struct sb_observation) == 32);
static_assert(sizeof(struct sb_outcome) == 16);
static_assert(sizeof(struct sb_scratch) == SB_BLOCK_BYTES);
static_assert(SB_OUTPUT + sizeof(struct sb_scratch) <= PAGE_SIZE);

extern struct sb_config sb_configure(u64, u64, u64);
extern struct sb_region sb_region(struct sb_config, u32);
extern struct sb_invalidation sb_invalidate(struct sb_mapping, u64, u64, bool);
extern size_t sb_runtime_size(void);
extern void sb_init(struct sb_runtime *, u64, struct sb_config, u64, struct sb_guest *);
extern const struct sb_stats *sb_snapshot(struct sb_runtime *, const struct sb_guest *, u32);
extern void sb_fault(struct sb_runtime *, u64);
extern void sb_interrupt(struct sb_runtime *, struct sb_guest *, struct user_pt_regs *);
extern void sb_resume(struct sb_runtime *, struct sb_guest *, struct user_pt_regs *,
		      struct sb_observation);
extern bool sb_syscall(struct sb_runtime *, const struct sb_guest *, struct user_pt_regs *);
extern void sb_transfer(struct sb_runtime *, struct sb_guest *);
extern void sb_probe_enter(struct sb_probe *, struct user_pt_regs *);
extern void sb_probe_recover(struct sb_probe *, struct user_pt_regs *);
extern bool sb_probe_syscall(struct sb_probe *, struct user_pt_regs *);
extern struct sb_outcome sb_break(struct sb_runtime *, struct sb_guest *, struct user_pt_regs *, u32);

struct sb_dynamic {
	unsigned long base;
	struct file *store;
	struct page *control_page;
	struct sb_runtime *state;
	struct sb_guest io;
	unsigned int pinned;
	int page_error;
	struct page *pages[];
};

#define owner (current->thread.boundary)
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
	if (owner.runtime || owner.probe.map.count)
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
	owner.runtime = file;
	owner.config = config;
	return 0;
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
		for_each_vma_range(vmi, vma, d->base + d->io.length)
			if (vma->vm_file == d->store || vma->vm_file == owner.runtime)
				vm_flags_clear(vma, VM_SEALED);
		do_munmap(mm, d->base, d->io.length, NULL);
		mmap_write_unlock(mm);
	}
	if (d->control_page)
		put_page(d->control_page);
	for (i = 0; i < d->io.slots; i++)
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

static int setup(struct sb_dynamic *d)
{
	struct file *file;
	struct page *page;
	struct vm_area_struct *vma;
	unsigned long base, pos;
	unsigned int i;
	int err = 0;

	file = shmem_file_setup("pv-cache", d->io.length, VM_NORESERVE);
	if (IS_ERR(file))
		return PTR_ERR(file);
	d->store = file;
	page = shmem_read_mapping_page(file->f_mapping, 0);
	if (IS_ERR(page))
		return PTR_ERR(page);
	d->control_page = page;
	d->io.control = page_address(page);
	set_page_dirty(page);

	/* Reserve before placing the pieces. Guard and unused runtime tail
	 * stay inaccessible. There is never a writable executable mapping. */
	base = vm_mmap(file, 0, d->io.length, PROT_NONE, MAP_SHARED, 0);
	if (IS_ERR_VALUE(base))
		return (long)base;
	d->base = base;
	for (i = 0; ; i++) {
		struct sb_region r = sb_region(owner.config, i);
		unsigned long addr;

		if (!r.length)
			break;
		addr = vm_mmap(r.image ? owner.runtime : file, base + r.offset,
			       r.length, r.protection, MAP_FIXED | MAP_SHARED,
			       r.image ? 0 : r.offset);
		if (IS_ERR_VALUE(addr))
			return (long)addr;
	}

	mmap_write_lock(current->mm);
	for (pos = base; pos < base + d->io.length; pos = vma->vm_end) {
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
const void *sb_linux_pinned(const struct sb_guest *io, struct sb_location at)
{
	const struct sb_dynamic *d = io->context;
	struct page *page = at.slot < io->slots ? d->pages[at.slot] : NULL;

	return page ? page_address(page) : NULL;
}

void *sb_linux_page(struct sb_guest *io, struct sb_location at, bool allocate)
{
	struct sb_dynamic *d = io->context;
	struct page *page;

	if (at.slot >= io->slots)
		return NULL;
	page = d->pages[at.slot];
	if (!page && allocate) {
		page = shmem_read_mapping_page(d->store->f_mapping, at.file_page);
		if (IS_ERR(page)) {
			d->page_error = -PTR_ERR(page);
			return NULL;
		}
		set_page_dirty(page);
		d->pages[at.slot] = page;
		d->pinned++;
	}
	return page ? page_address(page) : NULL;
}

void sb_linux_clear_index(struct sb_guest *io, u32 count)
{
	struct sb_dynamic *d = io->context;
	unsigned int i;

	for (i = 0; i < min(count, io->slots); i++)
		if (d->pages[i])
			clear_highpage(d->pages[i]);
}

void sb_linux_sync(const u8 *start, size_t len)
{
	sync_icache_aliases((unsigned long)start, (unsigned long)start + len);
}

static struct sb_mapping text_info(const struct vm_area_struct *vma)
{
	return (struct sb_mapping) {
		.start_code = vma->vm_mm->start_code,
		.end_code = vma->vm_mm->end_code,
		.executable = !!(vma->vm_flags & VM_EXEC),
		.vdso = sb_vdso_text(vma),
	};
}

/* Only mapping changes hold mmap_write_lock. A forced write can
 * revoke the text proof under a read lock, so that flag is one-way. */
void sb_vma_change(const struct vm_area_struct *vma, bool mapping_change)
{
	struct mm_struct *mm = vma->vm_mm;
	struct sb_invalidation change = sb_invalidate(text_info(vma), vma->vm_start,
						   vma->vm_end, mapping_change);

	if (change.revoke_text)
		WRITE_ONCE(mm->sb_text_changed, true);
	if (change.advance_generation)
		mm->sb_generation++;
}

/* Only Linux interprets VMAs and file ownership. The policy checks the
 * supplied facts before any force-read, including execute-only pages. */
struct sb_mapping sb_linux_mapping(u64 pc)
{
	struct mm_struct *mm = current->mm;
	struct sb_mapping m = {};
	struct vm_area_struct *vma;
	struct file *file;

	mmap_read_lock(mm);
	vma = vma_lookup(mm, pc);
	if (!vma)
		goto out;
	m = text_info(vma);
	m.present = 1;
	m.generation = mm->sb_generation;
	m.readable = !!(vma->vm_flags & VM_READ);
	m.writable = !!(vma->vm_flags & VM_WRITE);
	m.shared = !!(vma->vm_flags & VM_SHARED);
	m.special = !!(vma->vm_flags & (VM_IO | VM_PFNMAP));
	m.revoked = READ_ONCE(mm->sb_text_changed);
	file = vma->vm_file;
	if (file) {
		m.exec_file = file == rcu_access_pointer(mm->exe_file);
		m.denied_writes = atomic_read(&file_inode(file)->i_writecount) < 0;
		m.hsm = !!FMODE_FSNOTIFY_HSM(file->f_mode);
	}
out:
	mmap_read_unlock(mm);
	return m;
}

int sb_linux_read(u64 pc, u32 *source, u32 count)
{
	if (count > SB_WORDS)
		return -EINVAL;
	return access_process_vm(current, pc, source, count * sizeof(*source), FOLL_FORCE);
}

struct sb_observation sb_linux_observe(void)
{
	return (struct sb_observation) {
		.switches = current->nvcsw + current->nivcsw,
		.generation = READ_ONCE(current->mm->sb_generation),
		.epoch = seedbox_exclusive_epoch ? READ_ONCE(*seedbox_exclusive_epoch) : 0,
		.revoked = READ_ONCE(current->mm->sb_text_changed),
	};
}

static struct sb_scratch *scratch(const struct sb_guest *io)
{
	return io->control + SB_OUTPUT;
}

void sb_linux_stage(struct sb_guest *io, const struct sb_scratch *block)
{
	*scratch(io) = *block;
}

struct sb_scratch sb_linux_compiled(const struct sb_guest *io)
{
	return *scratch(io);
}

/* Called before return work, with IRQs enabled, on the first successful
 * exec and the first return in a child. An uncommitted exec keeps its cache. */
void sb_dynamic_prepare(void)
{
	struct sb_dynamic *d;
	unsigned int n = owner.config.pages;
	int err;

	d = kvzalloc(size_add(struct_size(d, pages, n), sb_runtime_size()), GFP_KERNEL_ACCOUNT);
	if (!d)
		failed(0, "task allocation", ENOMEM);
	d->io = (struct sb_guest) { d, owner.config.length, n };
	err = setup(d);
	if (err) {
		destroy(d);
		failed(0, "task mapping", -err);
	}
	/* The opaque state follows the naturally aligned page pointer array. */
	d->state = (void *)(d->pages + n);
	sb_init(d->state, d->base, owner.config,
		arm64_ftr_reg_user_value(&arm64_ftr_reg_ctrel0), &d->io);
	owner.dynamic = d;
}

long sb_dynamic_stats(unsigned long out, unsigned long size)
{
	struct sb_dynamic *d = owner.dynamic;
	const struct sb_stats *stats;

	if (!d || size != sizeof(*stats))
		return -EINVAL;
	stats = sb_snapshot(d->state, &d->io, d->pinned);
	return copy_to_user((void __user *)out, stats, size) ? -EFAULT : 0;
}

void sb_dynamic_transfer(void)
{
	struct sb_dynamic *d = owner.dynamic;

	if (d)
		sb_transfer(d->state, &d->io);
}

void sb_dynamic_fault(unsigned long address)
{
	if (owner.dynamic)
		sb_fault(owner.dynamic->state, address);
}

void sb_boundary_recover(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;

	if (d)
		sb_interrupt(d->state, &d->io, &regs->user_regs);
	else
		sb_probe_recover(&owner.probe, &regs->user_regs);
}

void sb_boundary_return(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;

	/* IRQs stay masked until the final redirect. */
	if (d)
		sb_resume(d->state, &d->io, &regs->user_regs, sb_linux_observe());
	else
		sb_probe_enter(&owner.probe, &regs->user_regs);
}

void sb_boundary_syscall(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;

	if (d) {
		if (!sb_syscall(d->state, &d->io, &regs->user_regs))
			failed(regs->pc, "invalid syscall gate", 0);
	} else if (!sb_probe_syscall(&owner.probe, &regs->user_regs)) {
		do_exit(125 << 8);
	}
}

bool sb_dynamic_break(struct pt_regs *regs, unsigned long esr)
{
	struct sb_dynamic *d = owner.dynamic;
	struct sb_outcome r = sb_break(d->state, &d->io, &regs->user_regs, esr_brk_comment(esr));
	void __user *addr = (void __user *)r.pc;

	if (d->page_error)
		failed(regs->pc, "cache page", d->page_error);
	switch (r.reason) {
	case SB_APPLICATION:
		return false;
	case SB_HANDLED:
		return true;
	case SB_UNALIGNED:
	case SB_TRUNCATED:
		force_sig_fault(SIGBUS, r.reason == SB_UNALIGNED ? BUS_ADRALN : BUS_ADRERR, addr);
		return true;
	case SB_UNMAPPED:
	case SB_DENIED:
		force_sig_fault(SIGSEGV, r.reason == SB_UNMAPPED ? SEGV_MAPERR : SEGV_ACCERR, addr);
		return true;
	case SB_UNSUPPORTED:
		failed(r.pc, "unsupported instruction", r.word);
	case SB_COMPILER_FAULT:
		failed(r.pc, "compiler trap", r.word);
	case SB_INVALID_BLOCK:
		failed(r.pc, "invalid block", r.word);
	default:
		failed(r.pc, "invalid fetch", r.word);
	}
}
