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

enum sb_entry_step {
	SB_INDIRECT_PROBE = 132,
	SB_BEFORE_RESTORE,
	SB_BEFORE_DEBIT,
	SB_CHECK_DEBIT,
	SB_DIRECT_CALL,
};

/* One aligned read supplies both the tag and the checked entry. A zero
 * guard means slow dispatch, including continuations and execute-only code. */
struct sb_bucket {
	u64 pc;
	u32 guard, head;
};

enum sb_link_kind { SB_SAVED, SB_PLAIN, SB_COND19, SB_TEST14 };

struct sb_link {
	u8 site, literal, kind;
};

struct sb_pending {
	u64 pc;
	u32 site;
	u8 kind;
};

/* The compiler always gets a full, private scratch block. */
struct sb_scratch {
	u64 pc, generation;
	u32 count, allowance, emitted, error;
	u32 source[SB_WORDS];
	struct sb_step steps[SB_EMITTED];
	u8 results[2], literals, uses[16], published, guard;
	struct sb_link links[2];
	u8 fixed, padding[4];
	u32 code[128];
};

/* Published entries never cross a page. Code comes first so its final
 * address is known before compilation. Then literals, source and steps. */
struct sb_block {
	u64 pc, generation;
	u32 next;
	u16 size, source;
	u8 count, allowance, emitted, results[2], flags, guard, guard_entry;
	u32 code[];
};

static u32 *original(struct sb_block *b)
{
	return (void *)b + b->source;
}

static struct sb_step *steps(struct sb_block *b)
{
	return (struct sb_step *)(original(b) + b->count);
}

struct sb_control {
	u64 regs[31], saved_credit, pc, generation;
	u32 credits, remaining;
	u64 resumes, ctr;
	u64 address, shape, epoch, value[2];
	u8 padding[SB_OUTPUT - 336];
	struct sb_scratch output;
};

static_assert(PAGE_SIZE == 4096);
static_assert(sizeof(struct sb_scratch) == SB_BLOCK_BYTES);
static_assert(offsetof(struct sb_scratch, code) == 512);
static_assert(offsetof(struct sb_block, next) == SB_NEXT);
static_assert(offsetof(struct sb_block, count) == SB_COUNT);
static_assert(offsetof(struct sb_block, allowance) == SB_ALLOWANCE);
static_assert(offsetof(struct sb_block, flags) == SB_FLAGS);
static_assert(offsetof(struct sb_block, guard_entry) == SB_GUARD_ENTRY);
static_assert(offsetof(struct sb_block, source) == SB_SOURCE);
static_assert(offsetof(struct sb_block, code) == SB_CODE);
static_assert(offsetof(struct sb_bucket, head) == SB_HEAD);
static_assert(offsetof(struct sb_control, credits) == SB_CREDITS);
static_assert(offsetof(struct sb_control, remaining) == SB_CREDITS + 4);
static_assert(offsetof(struct sb_control, saved_credit) == 31 * sizeof(u64));
static_assert(offsetof(struct sb_control, resumes) == SB_RESUMES);
static_assert(offsetof(struct sb_control, ctr) == 288);
static_assert(offsetof(struct sb_control, epoch) == 312);
static_assert(offsetof(struct sb_control, value) == 320);
static_assert(offsetof(struct sb_control, output) == SB_OUTPUT);
static_assert(sizeof(struct sb_control) <= PAGE_SIZE);
static_assert(SB_INDEX + SB_BUCKETS * sizeof(struct sb_bucket) == SB_ARENA);

struct sb_stats {
	u64 hits, misses, compilations, resets, charges, words, emitted, refreshes;
	u64 pages, row_bytes, peak_bytes, collisions, execute_only, abandoned;
};
static_assert(sizeof(struct sb_stats) == SB_STATS_BYTES);

enum sb_mode { LOGICAL, DISPATCH, COMPILING };

struct sb_dynamic {
	unsigned long base, length;
	struct file *store;
	struct page *control_page;
	struct sb_control *control;
	struct sb_stats stats;
	struct user_pt_regs saved;
	enum sb_mode mode;
	u32 used, capacity, remaining, available, cursor, row_bytes;
	bool compile, private_return, fixed, has_fixed;
	unsigned long ready, restart;
	unsigned long switches, fetched_generation;
	/* One forward edge per bucket. A collision just keeps a slow exit. */
	struct sb_pending pending[256];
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

static unsigned int arena_bytes(unsigned int capacity)
{
	return PAGE_ALIGN(min_t(unsigned int, SB_CACHE_BYTES, capacity * SB_BLOCK_BYTES));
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
	for (i = 0; i < SB_INDEX_PAGES + arena_bytes(d->capacity) / PAGE_SIZE; i++)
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
	d->length = SB_ARENA + arena_bytes(d->capacity);
	d->cursor = SB_ARENA;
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
	unsigned int n = SB_INDEX_PAGES + arena_bytes(owner.capacity) / PAGE_SIZE;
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
	/* A paid entry is looked up on resume. Each of the other period-1
	 * entries decremented W18 directly. No counter store on hot edges. */
	d->stats.hits = d->control->resumes + d->stats.charges * (owner.period - 1) +
		(owner.period - d->control->credits) - d->stats.misses;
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
		d->stats.pages++;
	}
	return page_address(page) + offset_in_page(off);
}

static struct sb_bucket *bucket(struct sb_dynamic *d, u64 pc)
{
	unsigned int i = ((pc ^ (pc >> 14)) >> 2) & (SB_BUCKETS - 1);

	return storage(d, SB_INDEX + i * sizeof(struct sb_bucket));
}

static void set_head(struct sb_bucket *index, struct sb_block *b, u32 off)
{
	/* This is the only writer and execution cannot resume until after
	 * returning from the kernel. No other thread shares this index. */
	index->pc = b->pc;
	index->guard = b->guard_entry ? off + b->guard_entry * 4 : 0;
	smp_store_release(&index->head, off);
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
	d->cursor = SB_ARENA;
	d->row_bytes = 0;
	d->has_fixed = false;
	memset(d->pending, 0, sizeof(d->pending));
	d->stats.resets++;
}

static unsigned int destination(struct sb_dynamic *d)
{
	return d->used == d->capacity || d->cursor == d->length ? SB_ARENA : d->cursor;
}

static struct sb_pending *pending(struct sb_dynamic *d, u64 pc)
{
	return &d->pending[(pc >> 2) % ARRAY_SIZE(d->pending)];
}

/* Patch one instruction while this task is in Linux at a logical PC.
 * A mutable destination always needs X17 and the full byte check. Fixed
 * text can skip X17 setup and branch straight to the debit. */
static void patch_branch(struct sb_dynamic *d, struct sb_pending edge,
			 struct sb_block *target, u32 dest, bool published)
{
	u32 site = edge.site, to = dest + 4 * target->guard_entry;
	u32 *word, insn;

	if (target->guard) {
		to -= 4; /* save X14 and X15 */
	} else if (edge.kind == SB_SAVED) {
		to += 4; /* restore X17 */
	} else {
		to += 8;
		if (edge.kind == SB_COND19 || edge.kind == SB_TEST14) {
			/* The conditional is followed by two three-word exits. */
			int delta = ((int)to - (int)site) / 4 + 6;
			int limit = edge.kind == SB_TEST14 ? BIT(13) : BIT(18);
			u32 mask = (2 * limit - 1) << 5;

			if (delta >= -limit && delta < limit) {
				word = storage(d, site - 6 * 4);
				insn = (*word & ~mask) | (((u32)delta << 5) & mask);
				goto patch;
			}
		}
		site -= 2 * 4; /* branch in place of the X17 save */
	}
	word = storage(d, site);
	insn = 0x14000000 | (((to - site) >> 2) & 0x03ffffff);
patch:
	WRITE_ONCE(*word, insn);
	if (published)
		sync_icache_aliases((unsigned long)word, (unsigned long)(word + 1));
}

static void link_branch(struct sb_dynamic *d, struct sb_scratch *out, u32 off,
			struct sb_link link)
{
	struct sb_pending edge = { .kind = link.kind };
	unsigned int dest, depth;

	if (!link.site)
		return;
	if (link.site >= out->emitted || !link.literal || link.literal > out->literals ||
	    link.kind > SB_TEST14 || (link.kind == SB_PLAIN && link.site < 2) ||
	    (link.kind >= SB_COND19 && link.site < 6))
		failed(out->pc, "invalid branch link", link.site);
	edge.site = off + SB_CODE + 4 * link.site;
	memcpy(&edge.pc, &out->code[128 - 2 * link.literal], sizeof(edge.pc));
	dest = edge.pc == out->pc ? off : bucket(d, edge.pc)->head;
	for (depth = 0; dest && depth < SB_CHAIN; depth++) {
		struct sb_block *target = storage(d, dest);

		if (target->pc == edge.pc && target->guard_entry)
			return patch_branch(d, edge, target, dest, false);
		dest = target->next;
	}
	*pending(d, edge.pc) = edge;
}

static void publish(struct sb_dynamic *d, unsigned long pc, u32 error)
{
	struct sb_scratch out = d->control->output;
	struct sb_block *block;
	unsigned int off, i, pool, size, words;
	struct sb_bucket *index;
	struct sb_pending *incoming;

	if (switches() != d->switches || d->fetched_generation != current->mm->sb_generation) {
		d->stats.abandoned++;
		return;
	}
	if (error)
		failed(pc + 4 * min(out.count, (u32)SB_WORDS), "unsupported instruction",
		       out.error);
	if (out.pc != pc || out.allowance != d->remaining || out.fixed != d->fixed ||
	    (out.fixed && (out.guard || out.emitted < 8 || out.allowance != SB_WORDS)) ||
	    !out.count || out.count > d->available || !out.emitted ||
	    out.emitted > SB_EMITTED || out.literals > ARRAY_SIZE(out.uses) ||
	    out.emitted + out.guard + 2 * out.literals > ARRAY_SIZE(out.code) ||
	    (out.guard && (out.guard < 4 || out.allowance != SB_WORDS)) ||
	    out.results[0] > 31 || out.results[1] > 31)
		failed(pc, "invalid block", out.count);
	for (i = 0; i < out.emitted; i++) {
		struct sb_step step = out.steps[i];

		step.word &= ~SB_LIVE_X18;
		if (step.word > out.count || step.restore > SB_DIRECT_CALL ||
		    (step.restore == SB_DIRECT_CALL && !out.literals) ||
		    (step.restore == 130 && step.word == out.count))
			failed(pc, "invalid recovery step", i);
	}

	off = destination(d);
	if (off == SB_ARENA && d->used)
		reset(d);
	index = bucket(d, pc);
	block = storage(d, off);
	words = out.emitted + out.guard;
	pool = ALIGN(words, 2);
	size = SB_CODE + pool * 4 + out.literals * 8;
	block->pc = pc;
	block->generation = out.generation;
	block->next = index->head;
	block->source = size;
	block->size = ALIGN(size + out.count * 4 + out.emitted * sizeof(struct sb_step), 8);
	block->count = out.count;
	block->allowance = out.allowance;
	block->emitted = out.emitted;
	block->flags = (out.published ? SB_PUBLISHED : 0) | (out.fixed ? SB_FIXED : 0);
	block->guard = out.guard;
	block->guard_entry = out.fixed ? SB_CODE / 4 + 2 :
		out.guard ? SB_CODE / 4 + out.emitted + 1 : 0;
	d->has_fixed |= out.fixed;
	memcpy(block->results, out.results, sizeof(out.results));
	memcpy(block->code, out.code, words * 4);
	incoming = pending(d, pc);
	if (block->guard_entry && incoming->site && incoming->pc == pc) {
		patch_branch(d, *incoming, block, off, true);
		incoming->site = 0;
	}
	for (i = 0; i < ARRAY_SIZE(out.links); i++)
		link_branch(d, &out, off, out.links[i]);
	memcpy(block->code + pool, out.code + 128 - 2 * out.literals, out.literals * 8);
	memcpy(original(block), out.source, out.count * 4);
	memcpy(steps(block), out.steps, out.emitted * sizeof(struct sb_step));
	sync_icache_aliases((unsigned long)block->code,
			    (unsigned long)(block->code + words));
	d->used++;
	d->cursor = off + block->size;
	if (offset_in_page(d->cursor) > PAGE_SIZE - SB_BLOCK_BYTES)
		d->cursor = PAGE_ALIGN(d->cursor);
	d->row_bytes += out.emitted * sizeof(struct sb_step);
	d->stats.row_bytes = max_t(u64, d->stats.row_bytes, d->row_bytes);
	d->stats.peak_bytes = max_t(u64, d->stats.peak_bytes, d->cursor - SB_ARENA);
	d->stats.compilations++;
	d->stats.words += out.count;
	d->stats.emitted += words;
	set_head(index, block, off);
	d->ready = off;
}

/* Kernel-provided vDSO code and private text backed by the write-denied
 * exec file can only change through a mapping change or forced write.
 * Both revoke this proof for the whole mm before returning to EL0. */
static bool fixed_text(struct vm_area_struct *vma, unsigned long pc, unsigned int len)
{
	struct mm_struct *mm = vma->vm_mm;
	struct file *file = vma->vm_file;

	if (vma->vm_flags & (VM_WRITE | VM_SHARED) || READ_ONCE(mm->sb_text_changed))
		return false;
	if (sb_vdso_text(vma))
		return true;
	return pc >= mm->start_code && pc + len <= mm->end_code &&
		file && file == rcu_access_pointer(mm->exe_file) &&
		!FMODE_FSNOTIFY_HSM(file->f_mode) && atomic_read(&file_inode(file)->i_writecount) < 0;
}

/* One executable page and at most one logical block. The mapping proof
 * and the bytes are independent: FOLL_FORCE by itself never grants exec. */
static void miss(struct sb_dynamic *d, unsigned long pc)
{
	struct sb_scratch *out = &d->control->output;
	struct mm_struct *mm = current->mm;
	struct vm_area_struct *vma;
	unsigned int off, len, depth;
	struct sb_bucket *index;
	u32 *link;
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
	d->fixed = readable && d->remaining == SB_WORDS && fixed_text(vma, pc, len);
	if (!readable)
		d->stats.execute_only++;
	mmap_read_unlock(mm);

	copied = access_process_vm(current, pc, out->source, len, FOLL_FORCE);
	if (generation != READ_ONCE(mm->sb_generation) || switches() != d->switches)
		return;
	if (copied != len) {
		force_sig_fault(SIGBUS, BUS_ADRERR, (void __user *)pc);
		return;
	}
	d->available = len / 4;
	index = bucket(d, pc);
	link = &index->head;
	off = *link;
	for (depth = 0; off && depth < SB_CHAIN; depth++) {
		struct sb_block *block = storage(d, off);

		if (block->pc == pc && block->allowance == d->remaining &&
		    block->count <= d->available &&
		    !memcmp(original(block), out->source, block->count * 4)) {
			block->generation = readable ? generation : 0;
			/* A JIT may restore an older version of the same PC. Make
			 * the validated version the first candidate on the next hit. */
			if (link != &index->head) {
				*link = block->next;
				block->next = index->head;
				set_head(index, block, off);
			}
			d->stats.refreshes++;
			d->ready = off;
			return;
		}
		d->stats.collisions++;
		link = &block->next;
		off = *link;
	}
	out->pc = pc;
	out->fixed = d->fixed;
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

/* The inline indirect probe, common lookup and destination guard all
 * displace the same pair. They never borrow any application register
 * encoded by the low bits of a normal recovery row. */
static void recover_fast(struct sb_dynamic *d, struct pt_regs *regs,
			 unsigned long pc, bool saved, bool paid)
{
	struct sb_control *c = d->control;

	d->remaining = paid ? SB_WORDS : 0;
	regs->pc = pc;
	if (saved) {
		regs->regs[14] = c->regs[14];
		regs->regs[15] = c->regs[15];
	}
	regs->regs[16] = c->regs[16];
	regs->regs[17] = c->regs[17];
}

static void recover_credit(struct sb_control *c, struct pt_regs *regs)
{
	c->credits = regs->regs[18];
	regs->regs[18] = c->regs[18];
}

static void recover_code(struct sb_dynamic *d, struct pt_regs *regs, unsigned long off)
{
	struct sb_control *c = d->control;
	unsigned int pos = 0, local = offset_in_page(off);
	struct sb_block *block;
	struct sb_step step;
	void *page;
	int reg;

	if (off >= d->cursor)
		goto invalid;
	/* Publication pins the page. Walk just the packed headers on this
	 * page. No allocation or second per-instruction index is needed. */
	page = page_address(d->pages[(off - SB_INDEX) / PAGE_SIZE]);
	for (;;) {
		block = page + pos;
		if (local < pos + SB_CODE || !block->size)
			goto invalid;
		if (local < pos + block->size)
			break;
		pos += block->size;
		if (pos > PAGE_SIZE - SB_BLOCK_BYTES)
			goto invalid;
	}
	local = (local - pos - SB_CODE) / 4;
	if (local >= block->emitted) {
		unsigned int end = block->emitted + block->guard;

		if (local >= end)
			goto invalid;
		recover_credit(c, regs);
		/* Only the successful restore and branch follow the debit.
		 * The last two words are the uncharged slow exit. */
		return recover_fast(d, regs, block->pc, local != block->emitted,
				    local == end - 4 || local == end - 3);
	}
	step = steps(block)[local];
	if (step.word & SB_LIVE_X18) {
		c->credits = c->saved_credit;
		step.word &= ~SB_LIVE_X18;
	} else {
		recover_credit(c, regs);
	}
	if (step.restore == SB_INDIRECT_PROBE)
		return recover_fast(d, regs, regs->regs[17], true, false);
	if (step.restore == SB_DIRECT_CALL) {
		/* BL installed LR. Its destination is the last literal, packed
		 * immediately after the aligned code, before any earlier ones. */
		unsigned int pool = ALIGN(block->emitted + block->guard, 2);

		memcpy(&regs->pc, block->code + pool, sizeof(regs->pc));
		regs->regs[16] = c->regs[16];
		d->remaining = 0;
		return;
	}
	if (step.restore >= SB_BEFORE_RESTORE) {
		/* Before SUB no debit has occurred. Zero after SUB means the
		 * trap still owes payment, so a retry starts with one credit. */
		regs->pc = block->pc;
		d->remaining = step.restore == SB_CHECK_DEBIT && c->credits ? SB_WORDS : 0;
		c->credits = c->credits ?: 1;
		regs->regs[16] = c->regs[16];
		if (step.restore == SB_BEFORE_RESTORE)
			regs->regs[17] = c->regs[17];
		return;
	}
	regs->pc = block->pc + 4 * step.word;
	d->remaining = block->allowance - step.word;
	if ((block->flags & SB_PUBLISHED) && step.word == block->count)
		d->remaining = 0;
	if (step.restore >= 128)
		return recover_exclusive(d, regs, block, step.restore);
	reg = (step.restore & 31) - 1;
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

	recover_credit(c, regs);
	/* Both sequences save X9..X14 and PC before using any scratch.
	 * The dispatcher leaves the application flags live throughout. */
	if (ip >= SB_FAST)
		return recover_fast(d, regs, regs->regs[17], ip != SB_FAST, false);
	if (ip == SB_SVC_GATE || ip == SB_SPECIAL_GATE) {
		regs->pc = regs->regs[17] - 4;
		d->remaining = 1;
	} else {
		unsigned long start = ip < SB_RESUME ? SB_ENTER : SB_RESUME;
		bool saved = ip >= start + 16;

		regs->pc = saved ? c->pc : regs->regs[17];
		if (saved)
			for (i = 9; i <= 14; i++)
				regs->regs[i] = c->regs[i];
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
	if ((d->has_fixed || d->fixed) && READ_ONCE(current->mm->sb_text_changed)) {
		/* A one-way transition for this mm. Reset touches only pinned
		 * index pages, and no physical application PC survives here. */
		d->compile = false;
		d->ready = 0;
		d->fixed = false;
		if (d->has_fixed)
			reset(d);
	}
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
		regs->regs[1] = d->base + destination(d) + SB_CODE;
		regs->regs[2] = d->base + SB_RUNTIME;
		regs->sp = d->base + SB_RUNTIME;
		regs->pc = d->base + SB_RUNTIME + SB_COMPILE;
		return;
	}
	c->regs[16] = regs->regs[16];
	c->regs[17] = regs->regs[17];
	c->regs[18] = regs->regs[18];
	c->remaining = d->remaining;
	c->pc = pc;
	regs->regs[16] = d->base;
	regs->regs[17] = pc;
	regs->regs[18] = c->credits;
	if (d->ready) {
		regs->pc = d->base + d->ready + SB_CODE;
		d->ready = 0;
	} else {
		regs->pc = d->base + SB_RUNTIME + (d->remaining ? SB_RESUME : SB_FAST);
	}
	d->mode = DISPATCH;
}

void sb_dynamic_syscall(struct pt_regs *regs)
{
	struct sb_dynamic *d = owner.dynamic;
	unsigned long next = regs->regs[17];

	if (d->mode != DISPATCH || regs->pc != d->base + SB_RUNTIME + SB_SVC_GATE + 4)
		failed(regs->pc, "invalid syscall gate", 0);
	recover_credit(d->control, regs);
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
	if ((ip == SB_PAY_GATE && imm == SB_PAY) ||
	    (imm == SB_LINK_PAY && !regs->regs[18] &&
	     regs->pc - d->base >= SB_ARENA && regs->pc - d->base < d->cursor)) {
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
