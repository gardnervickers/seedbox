/* SPDX-License-Identifier: GPL-2.0 */
#ifndef SB_AMD64_H
#define SB_AMD64_H

/* Private ABI of the opt-in AMD64 PV guest. */
#define SB_ARM_AMD64 0x53420200
#define SB_AMD64_STATS 0x53420201
#define SB_AMD64_STATS_BYTES 64

#if defined(__KERNEL__) && !defined(__ASSEMBLY__)
struct mm_struct;
struct pt_regs;
struct sb_dynamic;
struct sb_task {
	struct sb_dynamic *cache;
	unsigned int period;
	unsigned short capacity;
	bool active;
};

long sb_arm_amd64(unsigned long period, unsigned long capacity, unsigned long reserved);
long sb_amd64_stats(unsigned long out, unsigned long size);
void sb_amd64_release(struct mm_struct *mm);
void sb_amd64_transfer(void);
bool sb_user_enter(struct pt_regs *regs, unsigned int kind);
bool sb_user_return(struct pt_regs *regs);
void sb_boundary_charge(void);
#endif
#endif
