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

struct sb_step {
	u8 word, restore;
};

/* Mirror of the portable compiler's Block. Only the word index and one
 * spill location are needed to reconstruct interrupted instructions. */
struct sb_block {
	u64 pc, generation;
	u32 count, allowance, emitted, error;
	u32 source[SB_WORDS];
	struct sb_step steps[SB_EMITTED];
	u8 results[2], padding[30];
	u32 code[128];
};

struct sb_control {
	u64 regs[31], nzcv, pc, generation;
	u32 credits, remaining;
	u64 hits, ctr;
	u64 address, shape, epoch, value[2];
	u8 padding[SB_OUTPUT - 336];
	struct sb_block output;
};

static_assert(PAGE_SIZE == 4096);
static_assert(sizeof(struct sb_block) == SB_BLOCK_BYTES);
static_assert(offsetof(struct sb_block, source) == SB_SOURCE);
static_assert(offsetof(struct sb_block, code) == SB_CODE);
static_assert(offsetof(struct sb_control, credits) == SB_CREDITS);
static_assert(offsetof(struct sb_control, hits) == SB_HITS);
static_assert(offsetof(struct sb_control, ctr) == 288);
static_assert(offsetof(struct sb_control, epoch) == 312);
static_assert(offsetof(struct sb_control, value) == 320);
static_assert(offsetof(struct sb_control, output) == SB_OUTPUT);
static_assert(sizeof(struct sb_control) <= PAGE_SIZE);
static_assert(SB_INDEX + SB_BUCKETS * 4 == SB_ARENA);

struct sb_stats {
	u64 hits, misses, compilations, resets, charges, words, emitted, refreshes;
};

enum sb_mode { LOGICAL, DISPATCH, COMPILING };

struct sb_dynamic {
	unsigned long base, length;
	struct file *store;
	struct page *control_page;
	struct sb_control *control;
	struct sb_stats stats;
	struct user_pt_regs saved;
	enum sb_mode mode;
	u32 used, capacity, remaining, available;
	bool compile, private_return;
	unsigned long ready, restart;
	unsigned long switches, fetched_generation;
	/* Retain kernel aliases only for pages actually populated. */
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

	if (!period || period > U32_MAX || capacity > SB_MAX_BLOCKS ||
	    size < SB_COMPILE + 4 || size > SB_INDEX - SB_RUNTIME ||
	    !access_ok((void __user *)text, size))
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
	owner.capacity = capacity ?: SB_MAX_BLOCKS;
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
	for (i = 0; i < SB_INDEX_PAGES + DIV_ROUND_UP(d->capacity, 4); i++)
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

	d->capacity = owner.capacity;
	d->length = PAGE_ALIGN(SB_ARENA + d->capacity * SB_BLOCK_BYTES);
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

/* Called before return work, with IRQs enabled, on the first successful
 * exec and the first return in a child. An uncommitted exec keeps its cache. */
void sb_dynamic_prepare(void)
{
	struct sb_dynamic *d;
	unsigned int n = SB_INDEX_PAGES + DIV_ROUND_UP(owner.capacity, 4);
	int err;

	d = kvzalloc(struct_size(d, pages, n), GFP_KERNEL_ACCOUNT);
	if (!d)
		failed(0, "task allocation", ENOMEM);
	err = setup(d);
	if (err) {
		destroy(d);
		failed(0, "task mapping", -err);
	}
	owner.dynamic = d;
}

long sb_dynamic_stats(unsigned long out, unsigned long size)
{
	struct sb_dynamic *d = owner.dynamic;

	if (!d || size != sizeof(d->stats))
		return -EINVAL;
	d->stats.hits = d->control->hits;
	return copy_to_user((void __user *)out, &d->stats, size) ? -EFAULT : 0;
}

/* Slots are append-only between resets. A zero bucket is a miss. The
 * address is an offset from the task base, never a kernel pointer. */
static void *storage(struct sb_dynamic *d, unsigned int off)
{
	unsigned int i = (off - SB_INDEX) / PAGE_SIZE;
	struct page *page = d->pages[i];

	if (!page) {
		page = shmem_read_mapping_page(d->store->f_mapping, off / PAGE_SIZE);
		if (IS_ERR(page))
			failed(d->control->pc, "cache page", -PTR_ERR(page));
		set_page_dirty(page);
		d->pages[i] = page;
	}
	return page_address(page) + offset_in_page(off);
}

static u32 *bucket(struct sb_dynamic *d, u64 pc)
{
	unsigned int i = ((pc ^ (pc >> 14)) >> 2) & (SB_BUCKETS - 1);

	return storage(d, SB_INDEX + i * sizeof(u32));
}

static void reset(struct sb_dynamic *d)
{
	unsigned int i;

	/* This task is in the kernel with a logical PC. Neither a signal nor
	 * a sibling can enter its dispatcher before the whole reset completes. */
	for (i = 0; i < SB_INDEX_PAGES; i++)
		if (d->pages[i])
			clear_highpage(d->pages[i]);
	d->used = 0;
	d->stats.resets++;
}

static void publish(struct sb_dynamic *d, unsigned long pc, u32 error)
{
	struct sb_block *out = &d->control->output, *block;
	unsigned int off, i;
	u32 *index;

	if (error)
		failed(pc + 4 * min(out->count, (u32)SB_WORDS), "unsupported instruction",
		       out->error);
	if (d->used == d->capacity)
		reset(d);
	off = SB_ARENA + d->used * SB_BLOCK_BYTES;
	index = bucket(d, pc);
	block = storage(d, off);
	/* Validate the final private copy. A task cannot publish instructions
	 * without a complete, bounded recovery map for their executable part. */
	*block = *out;
	if (block->pc != pc || block->allowance != d->remaining ||
	    !block->count || block->count > d->available ||
	    !block->emitted || block->emitted > SB_EMITTED ||
	    block->results[0] > 31 || block->results[1] > 31)
		failed(pc, "invalid block", block->count);
	for (i = 0; i < block->emitted; i++) {
		struct sb_step step = block->steps[i];

		if (step.word > block->count || step.restore > 131)
			failed(pc, "invalid recovery step", i);
	}
	sync_icache_aliases((unsigned long)block->code,
			    (unsigned long)block->code + sizeof(block->code));
	d->used++;
	d->stats.compilations++;
	d->stats.words += block->count;
	d->stats.emitted += block->emitted;
	smp_store_release(index, off);
	d->ready = off;
}

/* One executable page and at most one logical block. The mapping proof
 * and the bytes are independent: FOLL_FORCE by itself never grants exec. */
static void miss(struct sb_dynamic *d, unsigned long pc)
{
	struct sb_block *out = &d->control->output;
	struct mm_struct *mm = current->mm;
	struct vm_area_struct *vma;
	unsigned int off, len;
	unsigned long generation;
	int copied, fault;
	bool readable;

	d->stats.misses++;
	if (pc & 3) {
		force_sig_fault(SIGBUS, BUS_ADRALN, (void __user *)pc);
		return;
	}
	len = min(PAGE_SIZE - offset_in_page(pc), 4UL * d->remaining);
	mmap_read_lock(mm);
	vma = vma_lookup(mm, pc);
	fault = vma ? SEGV_ACCERR : SEGV_MAPERR;
	if (!vma || !(vma->vm_flags & VM_EXEC) || vma->vm_flags & (VM_IO | VM_PFNMAP) ||
	    (pc >= d->base && pc < d->base + d->length)) {
		mmap_read_unlock(mm);
		force_sig_fault(SIGSEGV, fault, (void __user *)pc);
		return;
	}
	generation = mm->sb_generation;
	d->fetched_generation = generation;
	readable = vma->vm_flags & VM_READ;
	mmap_read_unlock(mm);

	copied = access_process_vm(current, pc, out->source, len, FOLL_FORCE);
	if (generation != READ_ONCE(mm->sb_generation) || switches() != d->switches)
		return;
	if (copied != len) {
		force_sig_fault(SIGBUS, BUS_ADRERR, (void __user *)pc);
		return;
	}
	d->available = len / 4;
	off = *bucket(d, pc);
	if (off) {
		struct sb_block *block = storage(d, off);

		if (block->pc == pc && block->allowance == d->remaining &&
		    block->count <= d->available &&
		    !memcmp(block->source, out->source, block->count * 4)) {
			block->generation = readable ? generation : 0;
			d->stats.refreshes++;
			d->ready = off;
			return;
		}
	}
	out->pc = pc;
	out->generation = readable ? generation : 0;
	out->count = d->available;
	out->allowance = d->remaining;
	out->emitted = out->error = 0;
	d->compile = true;
}

/* Explicit transfers include an edited sigreturn to the same numerical PC. */
void sb_dynamic_transfer(void)
{
	struct sb_dynamic *d = owner.dynamic;

	if (d) {
		d->control->epoch = 0;
		d->remaining = 0;
		d->compile = false;
		d->ready = 0;
		d->restart = 0;
	}
}

/* Fixed spills around a software exclusive. A successful STXR is the
 * commit point, even if the next instruction has not yet read its status.
 * No path reissues a completed store or decodes application memory here. */
static void recover_exclusive(struct sb_dynamic *d, struct pt_regs *regs,
			      struct sb_block *block, u8 action)
{
	struct sb_control *c = d->control;
	bool success = regs->regs[6] == 0;

	memcpy(regs->regs, c->regs, 8 * sizeof(u64));
	regs->regs[16] = c->regs[16];
	if (action == 129) {
		pt_regs_write_reg(regs, block->results[0], c->value[0]);
		pt_regs_write_reg(regs, block->results[1], c->value[1]);
	} else if (action == 130 && success) {
		c->epoch = 0;
		pt_regs_write_reg(regs, block->results[0], 0);
		regs->pc += 4;
		d->remaining--;
	} else if (action == 131) {
		c->epoch = 0;
		pt_regs_write_reg(regs, block->results[0], c->value[0]);
	}
}

static void recover_code(struct sb_dynamic *d, struct pt_regs *regs, unsigned long off)
{
	struct sb_control *c = d->control;
	unsigned int index = (off - SB_ARENA) / SB_BLOCK_BYTES;
	unsigned int word = (off & (SB_BLOCK_BYTES - 1)) - SB_CODE;
	struct sb_block *block;
	struct sb_step step;
	int reg;

	if (index >= d->used || word >= 4 * SB_EMITTED)
		goto invalid;
	/* Publication pins the page. No page fault or allocation on this path. */
	block = page_address(d->pages[(off - SB_INDEX) / PAGE_SIZE]) +
		(offset_in_page(off) & ~(SB_BLOCK_BYTES - 1));
	if (word / 4 >= block->emitted)
		goto invalid;
	step = block->steps[word / 4];
	reg = (step.restore & 31) - 1;
	regs->pc = block->pc + 4 * step.word;
	d->remaining = block->allowance - step.word;
	if (step.restore >= 128)
		return recover_exclusive(d, regs, block, step.restore);
	if (step.restore & 64) {
		regs->pc = regs->regs[17];
		d->remaining = 0;
	}
	if (!(step.restore & 32))
		regs->regs[16] = c->regs[16];
	if (reg >= 0)
		regs->regs[reg] = c->regs[reg];
	return;
invalid:
	regs->pc = 0;
	d->remaining = 0;
}

static void recover_dispatch(struct sb_dynamic *d, struct pt_regs *regs, unsigned long ip)
{
	struct sb_control *c = d->control;
	unsigned int i;

	/* Both entry sequences save X9..X14, PC and flags in that order.
	 * Before MRS the hardware still contains the original X9 and NZCV. */
	if (ip == SB_SVC_GATE || ip == SB_SPECIAL_GATE) {
		regs->pc = regs->regs[17] - 4;
		d->remaining = 1;
	} else {
		unsigned long start = ip < SB_RESUME ? SB_ENTER : SB_RESUME;
		bool saved = ip >= start + 24 || ip == SB_PAY_GATE;

		regs->pc = saved ? c->pc : regs->regs[17];
		if (saved || ip == start + 20)
			for (i = 9; i <= 14; i++)
				regs->regs[i] = c->regs[i];
		if (saved)
			regs->pstate = (regs->pstate & ~GENMASK(31, 28)) |
				(c->nzcv & GENMASK(31, 28));
		if (ip == SB_PAY_GATE || ip < SB_PAID)
			d->remaining = 0;
		else if (ip < SB_RESUME)
			d->remaining = SB_WORDS;
		else
			d->remaining = clamp_t(u32, c->remaining, 1, SB_WORDS);
	}
	regs->regs[16] = c->regs[16];
	regs->regs[17] = c->regs[17];
}

void sb_dynamic_recover(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;
	unsigned long off = regs->pc - d->base;

	if (d->mode == LOGICAL)
		return;
	if (d->mode == COMPILING) {
		regs->user_regs = d->saved;
	} else if (off >= SB_ARENA && off < d->length) {
		recover_code(d, regs, off);
	} else if (off >= SB_RUNTIME && off < SB_RUNTIME + SB_COMPILE) {
		recover_dispatch(d, regs, off - SB_RUNTIME);
	} else {
		regs->pc = 0;
		d->remaining = 0;
	}
	d->mode = LOGICAL;
}

void sb_dynamic_return(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;
	struct sb_control *c = d->control;
	unsigned long pc = regs->pc;

	if (d->restart && pc == d->restart)
		d->remaining = 1;
	d->restart = 0;
	c->generation = READ_ONCE(current->mm->sb_generation);
	/* The regular EL0 exit increments the PV epoch once. Carry a live
	 * reservation over that one increment only, and never over a guest
	 * switch, signal, syscall, device rendezvous or ordinary fault. */
	if (d->private_return && d->switches == switches() && c->epoch &&
	    c->epoch == READ_ONCE(*seedbox_exclusive_epoch))
		c->epoch++;
	else
		c->epoch = 0;
	d->private_return = false;
	if (d->switches != switches() || c->generation != d->fetched_generation) {
		d->compile = false;
		d->ready = 0;
	}
	d->switches = switches();
	if (d->compile) {
		d->compile = false;
		d->saved = regs->user_regs;
		d->mode = COMPILING;
		regs->regs[0] = d->base + SB_OUTPUT;
		regs->regs[1] = d->base + SB_ARENA + SB_CODE +
			(d->used == d->capacity ? 0 : d->used * SB_BLOCK_BYTES);
		regs->regs[2] = d->base + SB_RUNTIME;
		regs->sp = d->base + SB_RUNTIME;
		regs->pc = d->base + SB_RUNTIME + SB_COMPILE;
		return;
	}
	c->regs[16] = regs->regs[16];
	c->regs[17] = regs->regs[17];
	c->remaining = d->remaining;
	c->pc = pc;
	regs->regs[16] = d->base;
	regs->regs[17] = pc;
	if (d->ready) {
		regs->pc = d->base + d->ready + SB_CODE;
		d->ready = 0;
	} else {
		regs->pc = d->base + SB_RUNTIME + (d->remaining ? SB_RESUME : SB_ENTER);
	}
	d->mode = DISPATCH;
}

void sb_dynamic_syscall(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;
	unsigned long next = regs->regs[17];

	if (d->mode != DISPATCH || regs->pc != d->base + SB_RUNTIME + SB_SVC_GATE + 4)
		failed(regs->pc, "invalid syscall gate", 0);
	regs->regs[16] = d->control->regs[16];
	regs->regs[17] = d->control->regs[17];
	regs->pc = next;
	d->mode = LOGICAL;
	d->remaining = 0;
	d->restart = next - 4;
}

bool sb_dynamic_break(struct pt_regs *regs, unsigned long esr)
{
	struct sb_dynamic *d = owner.dynamic;
	unsigned long ip = regs->pc - d->base - SB_RUNTIME;
	unsigned int imm = esr_brk_comment(esr);

	if (ip == SB_PUBLISH_GATE && imm == SB_PUBLISH && d->mode == COMPILING) {
		u32 error = regs->regs[0];

		sb_dynamic_recover(regs);
		d->private_return = true;
		publish(d, regs->pc, error);
		return true;
	}
	if (d->mode != DISPATCH)
		return false;
	if (ip == SB_MISS_GATE && imm == SB_MISS) {
		sb_dynamic_recover(regs);
		d->private_return = true;
		miss(d, regs->pc);
		return true;
	}
	if (ip == SB_PAY_GATE && imm == SB_PAY) {
		sb_dynamic_recover(regs);
		d->private_return = true;
		sb_boundary_charge(regs);
		d->control->credits = owner.period;
		d->remaining = SB_WORDS;
		d->stats.charges++;
		return true;
	}
	return false;
}
