/* SPDX-License-Identifier: GPL-2.0 */
/* Private AArch64 ABI for the test-only per-task translator. */
#ifndef SB_DYNAMIC_H
#define SB_DYNAMIC_H
#define SB_ARM_DYNAMIC 0x53420100
#define SB_STATS       0x53420101

/* Offsets within a thread's mapping. Stack grows down towards a guard
 * page at 4096. The compiler never writes executable storage. */
#define SB_CONTROL      0
#define SB_STACK        0x2000
#define SB_RUNTIME      0x6000
#define SB_INDEX        0x10000
#define SB_TARGETS      0x20000
#define SB_ARENA        0x60000
#define SB_BUCKETS      16384
#define SB_MAX_BLOCKS   65536
#define SB_CACHE_BYTES  0x800000
#define SB_CHAIN        12
#define SB_BLOCK_BYTES  1024
#define SB_CODE         32
#define SB_WORDS        64
#define SB_EMITTED      96

/* The first instructions of the dispatcher are recoverable by position. */
#define SB_ENTER        0
#define SB_PAID         0x1c
#define SB_RESUME       0x40
#define SB_LOOKUP       0x60
#define SB_PAY_GATE     0x140
#define SB_MISS_GATE    0x144
#define SB_SVC_GATE     0x148
#define SB_PUBLISH_GATE 0x14c
#define SB_SPECIAL_GATE 0x150
#define SB_FAST         0x160
#define SB_SLOW         0x1a0
#define SB_COMPILE      0x200

#define SB_PC           256
#define SB_GENERATION   264
#define SB_CREDITS      272
#define SB_REMAINING    276
#define SB_RESUMES      280
#define SB_LIVE_X18     128
#define SB_OUTPUT       1024

#define SB_NEXT         16
#define SB_SOURCE       22
#define SB_COUNT        24
#define SB_ALLOWANCE    25
#define SB_FLAGS        29
#define SB_GUARD_ENTRY  31
#define SB_PUBLISHED    1
#define SB_FIXED        2
#define SB_STATS_BYTES  112
#define SB_PAY          0x520
#define SB_MISS         0x521
#define SB_PUBLISH      0x522
#define SB_SPECIAL      0x523
#define SB_LINK_PAY     0x524

#ifdef __KERNEL__
#ifndef __ASSEMBLY__
struct task_struct;
struct pt_regs;
struct sb_dynamic;
struct sb_boundary;

long sb_arm_dynamic(unsigned long period, unsigned long text,
		    unsigned long size, unsigned long capacity);
long sb_dynamic_stats(unsigned long out, unsigned long size);
void sb_dynamic_drop(struct task_struct *tsk);
void sb_dynamic_fork(struct task_struct *child);
void sb_dynamic_release(void);
void sb_dynamic_prepare(void);
void sb_dynamic_transfer(void);
void sb_dynamic_recover(struct pt_regs *regs);
void sb_dynamic_return(struct pt_regs *regs);
void sb_dynamic_syscall(struct pt_regs *regs);
bool sb_dynamic_break(struct pt_regs *regs, unsigned long esr);
#endif
#endif
#endif
