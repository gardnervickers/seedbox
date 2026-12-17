// SPDX-License-Identifier: GPL-2.0
/* ARM64 test kernel only. Copy immutable rows at arm time so return work
 * can recover and dispatch with IRQs masked and no user memory accesses. */
#include <linux/mm.h>
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/uaccess.h>
#include <asm/boundary.h>
#include <asm/esr.h>
#include <asm/ptrace.h>

static_assert(sizeof(struct sb_row) == SB_ROW_BYTES);

struct sb_recovered {
	u64 pc;
	u32 spill;
};

static_assert(sizeof(struct sb_map) == 4 + SB_MAX_ROWS * SB_ROW_BYTES);
static_assert(sizeof(struct sb_recovered) == 16);
extern bool sb_valid_map(const struct sb_map *);
extern int sb_dispatch_offset(const struct sb_map *, u64);
extern struct sb_recovered sb_probe_recover(const struct sb_map *, u64, u64, u64, u64);

long sb_boundary_arm(unsigned long rows, unsigned long count, unsigned long reserved)
{
	struct sb_boundary *b = &current->thread.boundary;
	struct sb_map map = {};

	if (reserved || !count || count > SB_MAX_ROWS)
		return -EINVAL;
	if (b->map.count || b->runtime)
		return -EBUSY;
	if (copy_from_user(map.rows, (void __user *)rows, count * sizeof(map.rows[0])))
		return -EFAULT;
	map.count = count;
	if (!sb_valid_map(&map))
		return -EINVAL;
	b->map = map;
	return 0;
}

static bool executable(unsigned long addr, unsigned long size)
{
	struct vm_area_struct *vma;
	bool ok;

	if (!access_ok((void __user *)addr, size))
		return false;
	mmap_read_lock(current->mm);
	vma = vma_lookup(current->mm, addr);
	ok = vma && (vma->vm_flags & VM_EXEC) && vma->vm_end - addr >= size;
	mmap_read_unlock(current->mm);
	return ok;
}

/* Called after START_THREAD has installed the original ELF entry. */
int sb_boundary_exec(unsigned long entry)
{
	struct sb_boundary *b = &current->thread.boundary;

	if (b->runtime) {
		b->active = true;
		return 0;
	}
	if (!b->map.count)
		return 0;
	if (!entry || (entry & 3) || !executable(entry, SB_BAD_PC + 4))
		return -ENOEXEC;
	b->base = entry;
	b->in_cache = false;
	b->charges = b->redirects = 0;
	return 0;
}

void sb_boundary_recover(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;
	struct sb_recovered r;

	if (b->dynamic)
		return sb_dynamic_recover(regs);
	if (!b->in_cache)
		return;
	r = sb_probe_recover(&b->map, b->base, regs->pc, b->logical_pc, regs->regs[17]);
	regs->pc = r.pc;
	if (r.spill < 31)
		regs->regs[r.spill] = regs->regs[16];
	regs->regs[16] = b->x16;
	b->in_cache = 0;
}

/* Never import PSTATE, SP or a kernel field from a user recovery record. */
void sb_boundary_return(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;
	int target;

	if (b->dynamic)
		return sb_dynamic_return(regs);
	if (!b->base)
		return;
	target = sb_dispatch_offset(&b->map, regs->pc - b->base);
	if (target < 0) {
		/* A terminal fixture stub cannot return to untranslated text. */
		regs->pc = b->base + SB_BAD_PC;
		return;
	}
	b->x16 = regs->regs[16];
	b->logical_pc = regs->pc;
	b->in_cache = 1;
	b->redirects++;
	regs->regs[16] = b->base + target;
	regs->pc = b->base + SB_DISPATCH;
}

/* X17 names the application successor. Linux rewinds it by four bytes
 * when restarting a syscall, which lands on the original gate branch. */
static void complete_gate(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;

	if (sb_dispatch_offset(&b->map, regs->regs[17] - b->base) < 0 ||
	    regs->regs[17] == b->base)
		do_exit(125 << 8);
	regs->pc = regs->regs[17];
	regs->regs[16] = b->x16;
	b->in_cache = 0;
}

void sb_boundary_syscall(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;

	if (b->dynamic)
		return sb_dynamic_syscall(regs);
	if (!b->base)
		return;
	if (!b->in_cache || regs->pc != b->base + SB_SYSCALL + 4)
		do_exit(125 << 8);
	complete_gate(regs);
}

/* Deliberately narrow FETCH probe: one aligned word on a readable,
 * executable mapping. The fixture has a stable, private address space. */
bool sb_boundary_break(struct pt_regs *regs, unsigned long esr)
{
	struct sb_boundary *b = &current->thread.boundary;
	unsigned long pc = regs->pc;
	unsigned long addr = regs->regs[0];
	u32 word;

	if (b->dynamic)
		return sb_dynamic_break(regs, esr);
	if (!b->in_cache)
		return false;
	if (pc == b->base + SB_PROGRESS && esr_brk_comment(esr) == SB_PAY_BRK) {
		complete_gate(regs);
		sb_boundary_charge(regs);
		b->charges++;
		return true;
	}
	if (pc == b->base + SB_FETCH && esr_brk_comment(esr) == SB_READ_BRK) {
		complete_gate(regs);
		if ((addr & 3) || !executable(addr, sizeof(word)) ||
		    get_user(word, (u32 __user *)addr))
			regs->regs[0] = -EFAULT;
		else
			regs->regs[0] = word;
		return true;
	}
	return false;
}
