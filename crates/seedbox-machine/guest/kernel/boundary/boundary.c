// SPDX-License-Identifier: GPL-2.0
/* ARM64 test kernel only. The fixture supplies one linear recovery interval
 * and fixed stubs. No user pointers are dereferenced on the final return. */
#include <linux/mm.h>
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/uaccess.h>
#include <asm/boundary.h>
#include <asm/esr.h>
#include <asm/ptrace.h>

long sb_boundary_arm(unsigned long reserved)
{
	struct sb_boundary *b = &current->thread.boundary;

	if (reserved)
		return -EINVAL;
	if (b->base || b->armed)
		return -EBUSY;
	b->armed = 1;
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

	if (!b->armed && !b->base)
		return 0;
	if (!entry || (entry & 3) || !executable(entry, SB_BAD_PC + 4))
		return -ENOEXEC;
	*b = (struct sb_boundary){ .base = entry };
	return 0;
}

/* A user task can fault while executing the two dispatch instructions,
 * before or after the add to X16. In either case use the saved target. */
void sb_boundary_recover(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;
	unsigned long offset;

	if (!b->in_cache)
		return;
	offset = regs->pc - b->base;
	if (offset == SB_DISPATCH || offset == SB_DISPATCH + 4)
		regs->pc = b->logical_pc;
	else if (offset >= SB_CACHE && offset < SB_DISPATCH)
		regs->pc -= SB_CACHE;
	else if (offset == SB_SYSCALL || offset == SB_PROGRESS || offset == SB_FETCH)
		/* Interrupted before the gate ran. Retry its branch. */
		regs->pc = regs->regs[17] - 4;
	else
		regs->pc = 0;
	regs->regs[16] = b->x16;
	b->in_cache = 0;
}

static bool logical_pc(const struct sb_boundary *b, unsigned long pc)
{
	return pc - b->base < SB_CACHE && !(pc & 3);
}

/* Never import PSTATE, SP or a kernel field from a user recovery record. */
void sb_boundary_return(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;

	if (!b->base)
		return;
	if (!logical_pc(b, regs->pc)) {
		/* A terminal fixture stub cannot return to untranslated text. */
		regs->pc = b->base + SB_BAD_PC;
		return;
	}
	b->x16 = regs->regs[16];
	b->logical_pc = regs->pc;
	b->in_cache = 1;
	b->redirects++;
	regs->regs[16] = regs->pc;
	regs->pc = b->base + SB_DISPATCH;
}

/* X17 names the application successor. Linux rewinds it by four bytes
 * when restarting a syscall, which lands on the original gate branch. */
static void complete_gate(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;

	if (!logical_pc(b, regs->regs[17]) || regs->regs[17] == b->base)
		do_exit(125 << 8);
	regs->pc = regs->regs[17];
	regs->regs[16] = b->x16;
	b->in_cache = 0;
}

void sb_boundary_syscall(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;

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
