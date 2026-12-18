/* SPDX-License-Identifier: GPL-2.0 */
/* Private to the hand-assembled, three-page ARM64 boundary experiment. */
#ifndef SEEDBOX_BOUNDARY_H
#define SEEDBOX_BOUNDARY_H
#include "dynamic.h"
#define SB_ARM_EXEC 0x53420001
#define SB_CHARGES  0x53420002
#define SB_REDIRECTS 0x53420003
#define SB_CACHE    4096
#define SB_DISPATCH 8192
#define SB_SYSCALL  (SB_DISPATCH + 8)
#define SB_PROGRESS (SB_DISPATCH + 12)
#define SB_FETCH    (SB_DISPATCH + 16)
#define SB_BAD_PC   (SB_DISPATCH + 20)
#define SB_PAY_BRK  0x510
#define SB_READ_BRK 0x511

/* PC offsets are bytes from the start of their respective pages. */
#define SB_MAX_ROWS 64
#define SB_ROW_BYTES 8
#define SB_LINEAR  0   /* one logical instruction per emitted word */
#define SB_EXPAND  1   /* restart the whole sequence at its first word */
#define SB_RESTORE 2   /* recovery only, restore one GPR from physical X16 */

#ifdef __KERNEL__
#ifndef __ASSEMBLY__
struct pt_regs;
struct user_pt_regs;
struct sb_row {
	u16 start, end, pc;
	u8 kind, reg;
};

struct sb_map {
	unsigned int count;
	struct sb_row rows[SB_MAX_ROWS];
};

struct sb_probe {
	u64 base, x16, logical_pc, charges, redirects;
	u32 in_cache;
	struct sb_map map;
};

struct sb_config {
	u32 capacity, length, period, image_span, pages;
};

struct sb_boundary {
	struct file *runtime;
	struct sb_dynamic *dynamic;
	struct sb_config config;
	bool active;
	struct sb_probe probe;
};

long sb_boundary_arm(unsigned long rows, unsigned long count, unsigned long reserved);
void sb_boundary_fork(struct task_struct *child);
int sb_boundary_exec(unsigned long entry);
void sb_boundary_recover(struct sb_dynamic *, struct sb_probe *, struct user_pt_regs *);
void sb_boundary_return(struct sb_dynamic *, struct sb_probe *, struct user_pt_regs *);
bool sb_boundary_syscall(struct sb_dynamic *, struct sb_probe *, struct user_pt_regs *);
__cold __noreturn void sb_bad_syscall(unsigned long pc);
bool sb_boundary_break(struct pt_regs *regs, unsigned long esr);
void sb_boundary_charge(void);
#endif
#endif
#endif
