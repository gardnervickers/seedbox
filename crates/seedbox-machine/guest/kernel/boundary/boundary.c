// SPDX-License-Identifier: GPL-2.0
/* ARM64 test kernel only. Copy immutable rows at arm time so return work
 * can recover and dispatch with IRQs masked and no user memory accesses. */
#include <linux/file.h>
#include <linux/mm.h>
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/uaccess.h>
#include <asm/boundary.h>
#include <asm/esr.h>
#include <asm/ptrace.h>

static_assert(sizeof(struct sb_row) == SB_ROW_BYTES);

enum sb_gate { SB_APPLICATION, SB_INVALID, SB_PAYMENT, SB_READ, SB_READ_FAULT };

static_assert(sizeof(struct sb_map) == 4 + SB_MAX_ROWS * SB_ROW_BYTES);
static_assert(offsetof(struct sb_probe, map) == 44);
static_assert(sizeof(struct sb_probe) == 560);
extern u32 sb_probe_rows(u64, u64);
extern bool sb_probe_install(struct sb_probe *, const struct sb_map *);
extern u32 sb_probe_span(u64);
extern void sb_probe_start(struct sb_probe *, u64);
extern void sb_probe_enter(struct sb_probe *, struct user_pt_regs *);
extern void sb_probe_recover(struct sb_probe *, struct user_pt_regs *);
extern bool sb_probe_syscall(struct sb_probe *, struct user_pt_regs *);
extern enum sb_gate sb_probe_break(struct sb_probe *, struct user_pt_regs *, u32);

long sb_boundary_arm(unsigned long rows, unsigned long count, unsigned long reserved)
{
	struct sb_boundary *b = &current->thread.boundary;
	struct sb_map map = { .count = sb_probe_rows(count, reserved) };

	if (!map.count)
		return -EINVAL;
	if (b->probe.map.count || b->runtime)
		return -EBUSY;
	if (copy_from_user(map.rows, (void __user *)rows, map.count * sizeof(map.rows[0])))
		return -EFAULT;
	return sb_probe_install(&b->probe, &map) ? 0 : -EINVAL;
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
	u32 span;

	if (b->runtime) {
		b->active = true;
		return 0;
	}
	if (!b->probe.map.count)
		return 0;
	span = sb_probe_span(entry);
	if (!span || !executable(entry, span))
		return -ENOEXEC;
	sb_probe_start(&b->probe, entry);
	return 0;
}

/* arch_dup_task_struct cleared shallow copies. The child gets its own
 * dynamic mapping, or keeps its private probe map with fresh counters. */
void sb_boundary_fork(struct task_struct *child)
{
	struct sb_boundary *b = &child->thread.boundary;

	if (current->thread.boundary.runtime)
		b->runtime = get_file(current->thread.boundary.runtime);
	else if (b->probe.base)
		sb_probe_start(&b->probe, b->probe.base);
}

void sb_boundary_recover(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;

	if (b->dynamic)
		return sb_dynamic_recover(regs);
	sb_probe_recover(&b->probe, &regs->user_regs);
}

void sb_boundary_return(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;

	if (b->dynamic)
		return sb_dynamic_return(regs);
	sb_probe_enter(&b->probe, &regs->user_regs);
}

void sb_boundary_syscall(struct pt_regs *regs)
{
	struct sb_boundary *b = &current->thread.boundary;

	if (b->dynamic)
		return sb_dynamic_syscall(regs);
	if (!sb_probe_syscall(&b->probe, &regs->user_regs))
		do_exit(125 << 8);
}

bool sb_boundary_break(struct pt_regs *regs, unsigned long esr)
{
	struct sb_boundary *b = &current->thread.boundary;
	unsigned long addr = regs->regs[0];
	u32 word;

	if (b->dynamic)
		return sb_dynamic_break(regs, esr);
	switch (sb_probe_break(&b->probe, &regs->user_regs, esr_brk_comment(esr))) {
	case SB_APPLICATION:
		return false;
	case SB_PAYMENT:
		sb_boundary_charge(regs);
		return true;
	case SB_READ:
		if (executable(addr, sizeof(word)) && !get_user(word, (u32 __user *)addr)) {
			regs->regs[0] = word;
			return true;
		}
		fallthrough;
	case SB_READ_FAULT:
		regs->regs[0] = -EFAULT;
		return true;
	default:
		do_exit(125 << 8);
	}
}
