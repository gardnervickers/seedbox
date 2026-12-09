/* SPDX-License-Identifier: GPL-2.0 */
/*
 * EL0 fast path for clock_gettime and gettimeofday (seedbox_fast.c). The EL0
 * 64-bit synchronous vector branches here instead of to el0t_64_sync. All of
 * it lives in .seedbox.text, which the linker script places in the padding
 * after the hypervisor text, so every existing kernel address is unchanged:
 * interrupted PCs feed the guest RNG, and a moved kernel would move simulated
 * time for that reason alone.
 *
 * On entry sp already holds the reserved pt_regs frame and every GPR is the
 * application's. x0/x1 are saved first; the rest of a C call's clobbers only
 * for an SVC with x8 = 113 (clock_gettime) or 169 (gettimeofday). A handled
 * call returns 0 in x0, every other register unchanged, after publishing the
 * exception-return epoch and CLREX exactly as kernel_exit 0 does. Anything
 * else restores every register and takes el0t_64_sync from its first
 * instruction. No alternatives (their table would grow): the per-CPU load
 * uses TPIDR_EL1 (the guest kernel runs at EL1, never VHE), and the post-ERET
 * barrier is the non-SB sequence. With KPTI's nG mappings every call takes the
 * full path, which owns the trampoline exit. The other work kernel_entry and
 * kernel_exit do for EL0 is configured out of this kernel (shadow call stack,
 * pointer authentication, MTE, software PAN, pseudo-NMI, the Cortex-A55
 * speculative-load erratum); check-config.py fails the build if any comes back.
 */
#include <linux/linkage.h>
#include <asm/asm-offsets.h>
#include <asm/assembler.h>
#include <asm/esr.h>

	.pushsection ".seedbox.text", "ax"
SYM_CODE_START(__efistub_seedbox_el0t_64_sync_fast)
	stp	x0, x1, [sp, #16 * 0]
	/* With KPTI (nG mappings) the full path's trampoline exit is needed. */
	adrp	x0, arm64_use_ng_mappings
	ldrb	w0, [x0, :lo12:arm64_use_ng_mappings]
	cbnz	w0, .Lrestore01
	mrs	x0, esr_el1
	lsr	w0, w0, #ESR_ELx_EC_SHIFT
	cmp	w0, #ESR_ELx_EC_SVC64
	b.ne	.Lrestore01
	cmp	x8, #113
	b.eq	.Ltry
	cmp	x8, #169
	b.ne	.Lrestore01
.Ltry:
	stp	x2, x3, [sp, #16 * 1]
	stp	x4, x5, [sp, #16 * 2]
	stp	x6, x7, [sp, #16 * 3]
	stp	x8, x9, [sp, #16 * 4]
	stp	x10, x11, [sp, #16 * 5]
	stp	x12, x13, [sp, #16 * 6]
	stp	x14, x15, [sp, #16 * 7]
	stp	x16, x17, [sp, #16 * 8]
	str	x18, [sp, #16 * 9]
	stp	x29, x30, [sp, #S_LR - 8]
	mrs	x9, sp_el0
	str	x9, [sp, #S_SP]
	/* A faulting store in the call takes a nested EL1 abort, which leaves
	 * its own ELR, SPSR and ESR behind: keep the SVC's for the eret or the
	 * full path (ESR in the orig_x0 slot, which kernel_entry leaves alone). */
	mrs	x9, elr_el1
	mrs	x10, spsr_el1
	stp	x9, x10, [sp, #S_PC]
	mrs	x9, esr_el1
	str	x9, [sp, #S_PSTATE + 8]
	/* ldr_this_cpu without its VHE alternative: this guest runs at EL1. */
	adr_l	x9, __entry_task
	mrs	x10, tpidr_el1
	ldr	x9, [x9, x10]
	msr	sp_el0, x9
	mov	x29, xzr
	ldp	x0, x1, [sp, #16 * 0]
	mov	x2, x8
	bl	__efistub_seedbox_fast_syscall
	ldr	x9, [sp, #S_SP]
	msr	sp_el0, x9
	ldp	x9, x10, [sp, #S_PC]
	msr	elr_el1, x9
	msr	spsr_el1, x10
	cbnz	w0, .Lrestore
	adrp	x0, seedbox_exclusive_epoch
	add	x0, x0, :lo12:seedbox_exclusive_epoch
	ldr	x0, [x0]
	ldr	x1, [x0]
	add	x1, x1, #1
	str	x1, [x0]
	msr	tpidrro_el0, x1
	clrex
	ldr	x1, [sp, #8]
	ldp	x2, x3, [sp, #16 * 1]
	ldp	x4, x5, [sp, #16 * 2]
	ldp	x6, x7, [sp, #16 * 3]
	ldp	x8, x9, [sp, #16 * 4]
	ldp	x10, x11, [sp, #16 * 5]
	ldp	x12, x13, [sp, #16 * 6]
	ldp	x14, x15, [sp, #16 * 7]
	ldp	x16, x17, [sp, #16 * 8]
	ldr	x18, [sp, #16 * 9]
	ldp	x29, x30, [sp, #S_LR - 8]
	mov	x0, xzr
	add	sp, sp, #PT_REGS_SIZE
	eret
	dsb	nsh
	isb
.Lrestore:
	ldr	x9, [sp, #S_PSTATE + 8]
	msr	esr_el1, x9
	ldp	x2, x3, [sp, #16 * 1]
	ldp	x4, x5, [sp, #16 * 2]
	ldp	x6, x7, [sp, #16 * 3]
	ldp	x8, x9, [sp, #16 * 4]
	ldp	x10, x11, [sp, #16 * 5]
	ldp	x12, x13, [sp, #16 * 6]
	ldp	x14, x15, [sp, #16 * 7]
	ldp	x16, x17, [sp, #16 * 8]
	ldr	x18, [sp, #16 * 9]
	ldp	x29, x30, [sp, #S_LR - 8]
.Lrestore01:
	ldp	x0, x1, [sp, #16 * 0]
	b	__efistub_seedbox_el0t_64_sync
SYM_CODE_END(__efistub_seedbox_el0t_64_sync_fast)
	.popsection
