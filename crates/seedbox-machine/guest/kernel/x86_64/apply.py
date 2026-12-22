#!/usr/bin/env python3
"""Apply narrowly checked x86-64 PV ABI 3 edits to pristine Linux 6.12.112.

This is an experimental dedicated guest kernel, not a general Linux patch. It
fails on source drift and on reapplication.
"""
import argparse
from pathlib import Path

HERE = Path(__file__).resolve().parent


def replace(text, old, new, count=1):
    if text.count(old) != count:
        raise ValueError(f"expected {count} occurrences of {old!r}, found {text.count(old)}")
    return text.replace(old, new)


def changes(root):
    edits = {}

    def edit(path, fn):
        edits[path] = fn(edits.get(path, None) or (root / path).read_text())

    edit("arch/x86/kernel/Makefile", lambda s: replace(
        s, "obj-y\t\t\t+= ebda.o\n", "obj-y\t\t\t+= ebda.o\nobj-y\t\t\t+= seedbox.o\n"))

    # Kernel relaxation loops make bounded PV progress even without a syscall
    # or clock read. Keep vDSO, setup and decompressor PAUSE instructions raw.
    guard = "#if !defined(BUILD_VDSO) && !defined(__DISABLE_EXPORTS) && !defined(_SETUP)\n"
    edit("arch/x86/include/asm/vdso/processor.h", lambda s: replace(replace(
        s,
        "/* REP NOP (PAUSE) is a good thing to insert into busy-wait loops. */",
        guard + "extern void seedbox_cpu_relax(void);\n#endif\n\n"
        "/* REP NOP (PAUSE) is a good thing to insert into busy-wait loops. */"),
        '\tasm volatile("rep; nop" ::: "memory");\n',
        '\tasm volatile("rep; nop" ::: "memory");\n' + guard + "\tseedbox_cpu_relax();\n#endif\n"))

    # Kernel TSC reads return PV time. The vDSO and boot decompressor keep the
    # raw instruction; application mode traps through CR4.TSD.
    def msr(s):
        s = replace(
            s,
            "static __always_inline unsigned long long rdtsc(void)\n{",
            "#if !defined(BUILD_VDSO) && !defined(__DISABLE_EXPORTS)\n"
            "extern unsigned long long seedbox_rdtsc(void);\n"
            "static __always_inline unsigned long long rdtsc(void)\n{\n\treturn seedbox_rdtsc();\n}\n"
            "static __always_inline unsigned long long rdtsc_ordered(void)\n{\n\treturn seedbox_rdtsc();\n}\n"
            "#else\n"
            "static __always_inline unsigned long long rdtsc(void)\n{")
        return replace(
            s,
            "\t\t\t:: \"ecx\");\n\n\treturn EAX_EDX_VAL(val, low, high);\n}\n",
            "\t\t\t:: \"ecx\");\n\n\treturn EAX_EDX_VAL(val, low, high);\n}\n#endif\n")
    edit("arch/x86/include/asm/msr.h", msr)

    # Emulate application RDTSC/RDTSCP ahead of the UMIP fixup.
    def traps(s):
        s = replace(s, "#include <asm/traps.h>\n", "#include <asm/traps.h>\n#include <asm/seedbox.h>\n")
        return replace(
            s,
            "\tcond_local_irq_enable(regs);\n\n\tif (static_cpu_has(X86_FEATURE_UMIP)) {\n",
            "\tcond_local_irq_enable(regs);\n\n"
            "\tif (user_mode(regs) && seedbox_emulate_user_tsc(regs))\n\t\tgoto exit;\n\n"
            "\tif (static_cpu_has(X86_FEATURE_UMIP)) {\n")
    edit("arch/x86/kernel/traps.c", traps)

    # Every 64-bit syscall charges the published PV price.
    def entry(s):
        s = replace(s, "#include <asm/traps.h>\n", "#include <asm/traps.h>\n#include <asm/seedbox.h>\n")
        return replace(
            s,
            "\tinstrumentation_begin();\n\n\tif (!do_syscall_x64(regs, nr)",
            "\tinstrumentation_begin();\n\tseedbox_syscall_progress(nr);\n\n\tif (!do_syscall_x64(regs, nr)")
    edit("arch/x86/entry/common.c", entry)

    # Guest time moves only at kernel rendezvous, so every tick interrupts the
    # kernel and tick accounting would charge translated compute as system
    # time. Count a tick that interrupts a progress charge as user time. Only
    # the accounting changes: RCU and the scheduler still see kernel mode.
    def user_ticks(s):
        s = replace(s, "#include <asm/io.h>\n", "#include <asm/io.h>\n#include <asm/seedbox.h>\n")
        return replace(s, "\taccount_process_tick(p, user_tick);\n",
                       "\taccount_process_tick(p, user_tick || seedbox_user_tick());\n")
    edit("kernel/time/timer.c", user_ticks)

    # A direct reclaim attempt costs guest time. Otherwise an allocator retrying
    # until an OOM victim exits stops the clock, so neither the tick that would
    # schedule the victim nor the OOM reaper's timer ever comes.
    def reclaim_progress(s):
        s = replace(s, "#include <asm/div64.h>\n", "#include <asm/div64.h>\n#include <asm/seedbox.h>\n")
        return replace(s,
            "\tif (current->flags & PF_MEMALLOC)\n\t\tgoto nopage;\n\n\t/* Try direct reclaim and then allocating */\n",
            "\tif (current->flags & PF_MEMALLOC)\n\t\tgoto nopage;\n\n\tseedbox_reclaim_progress();\n\n"
            "\t/* Try direct reclaim and then allocating */\n")
    edit("mm/page_alloc.c", reclaim_progress)

    # x86 Linux makes an entry more permissive without a TLB flush and accepts
    # a second fault from a processor that still holds the old translation.
    # Whether it does depends on the host, and Linux counts the fault in guest
    # RAM. Flush, as the ARM guest's version of this function does. mprotect
    # already flushes every entry whose permissions change.
    edit("arch/x86/mm/pgtable.c", lambda s: replace(s,
        "\tint changed = !pte_same(*ptep, entry);\n\n"
        "\tif (changed && dirty)\n\t\tset_pte(ptep, entry);\n",
        "\tint changed = !pte_same(*ptep, entry);\n\n"
        "\tif (changed && dirty) {\n\t\tset_pte(ptep, entry);\n"
        "\t\tflush_tlb_page(vma, address);\n\t}\n"))

    # Fixed 1 GHz TSC and the PV timer instead of HPET/PIT calibration and ticks.
    def x86_init(s):
        s = replace(s, "#include <asm/iommu.h>\n", "#include <asm/iommu.h>\n#include <asm/seedbox.h>\n")
        s = replace(s, "\t\t.timer_init\t\t= hpet_time_init,\n", "\t\t.timer_init\t\t= seedbox_timer_init,\n")
        return replace(
            s,
            "\t.calibrate_cpu\t\t\t= native_calibrate_cpu_early,\n\t.calibrate_tsc\t\t\t= native_calibrate_tsc,\n",
            "\t.calibrate_cpu\t\t\t= seedbox_tsc_khz,\n\t.calibrate_tsc\t\t\t= seedbox_tsc_khz,\n")
    edit("arch/x86/kernel/x86_init.c", x86_init)

    # All three fixed PV virtio windows share the same status/ACK page ABI.
    # Queue/configuration accesses and the PIC's unmask rendezvous stay intact.
    def virtio_mmio(s):
        s = replace(s, "#include <uapi/linux/virtio_mmio.h>\n",
                    "#include <uapi/linux/virtio_mmio.h>\n#include <asm/seedbox.h>\n")
        return replace(s,
            "\tstatus = readl(vm_dev->base + VIRTIO_MMIO_INTERRUPT_STATUS);\n"
            "\twritel(status, vm_dev->base + VIRTIO_MMIO_INTERRUPT_ACK);\n",
            "\tstatus = seedbox_virtio_interrupt(platform_get_resource(\n"
            "\t\tvm_dev->pdev, IORESOURCE_MEM, 0)->start);\n")
    edit("drivers/virtio/virtio_mmio.c", virtio_mmio)

    # The master PIC's hot mask/EOI operations publish one shared update.
    # Unmask always exits before IRQ restore. Boot/probe and slave operations
    # retain their port protocol; all supported device lines are on the master.
    def pic(s):
        s = replace(s, "#include <asm/i8259.h>\n",
                    "#include <asm/i8259.h>\n#include <asm/seedbox.h>\n")
        mask = "\t\toutb(cached_master_mask, PIC_MASTER_IMR);\n"
        s = replace(s, mask, "\t\tseedbox_pic_update(cached_master_mask, 0);\n", 3)
        start = s.index("static void unmask_8259A_irq(")
        end = s.index("static void enable_8259A_irq(", start)
        s = s[:start] + replace(s[start:end],
            "seedbox_pic_update(cached_master_mask, 0)",
            "seedbox_pic_unmask(cached_master_mask)") + s[end:]
        s = replace(s,
            "\t\tinb(PIC_MASTER_IMR);\t/* DUMMY - (do we need this?) */\n"
            "\t\tseedbox_pic_update(cached_master_mask, 0);\n"
            "\t\toutb(0x60+irq, PIC_MASTER_CMD);\t/* 'Specific EOI to master */\n",
            "\t\tseedbox_pic_update(cached_master_mask, irqmask);\n")
        return s
    edit("arch/x86/kernel/i8259.c", pic)

    edit("arch/x86/include/asm/fixmap.h", lambda s: replace(
        s, "\tFIX_EARLYCON_MEM_BASE,\n",
        "\tFIX_EARLYCON_MEM_BASE,\n\tFIX_SEEDBOX_TIME,\n\tFIX_SEEDBOX_EVENT,\n"))

    def setup(s):
        s = replace(s, "#include <asm/proto.h>\n", "#include <asm/proto.h>\n#include <asm/seedbox.h>\n")
        return replace(s, "\ttsc_early_init();\n", "\tseedbox_time_init();\n\ttsc_early_init();\n")
    edit("arch/x86/kernel/setup.c", setup)

    # The PV platform has no ACPI reset register, keyboard controller, EFI or
    # BIOS. The default fallback chain would spin on absent ports and finally
    # execute empty real-mode memory without any exit. A triple fault is the
    # platform's only architectural reset; the worker reports it as a crash.
    edit("kernel/reboot.c", lambda s: replace(
        s, "enum reboot_type reboot_type = BOOT_ACPI;\n",
        "/* Seedbox x86 PV: triple fault is the only platform reset. */\n"
        "enum reboot_type reboot_type = BOOT_TRIPLE;\n"))

    # CR4.TSD must stay set for every task: PR_SET_TSC cannot re-enable host time.
    edit("arch/x86/kernel/process.c", lambda s: replace(
        s, "int set_tsc_mode(unsigned int val)\n{\n",
        "int set_tsc_mode(unsigned int val)\n{\n\treturn -EINVAL;\n"))

    # Initial x87/SSE/AVX state needs one saved representation in guest RAM.
    # SSE's MXCSR rules depend on the XSAVE format; standard saves stay intact.
    edit("arch/x86/kernel/fpu/xstate.h", lambda s: replace(replace(
        s,
        "static inline void os_xsave(struct fpstate *fpstate)",
        "void seedbox_canonicalize_task_xstate(struct fpstate *fpstate);\n\n"
        "static inline void os_xsave(struct fpstate *fpstate)"),
        "\tXSTATE_XSAVE(&fpstate->regs.xsave, lmask, hmask, err);\n\n"
        "\t/* We should never fault when copying to a kernel buffer: */\n"
        "\tWARN_ON_FPU(err);\n",
        "\tXSTATE_XSAVE(&fpstate->regs.xsave, lmask, hmask, err);\n\n"
        "\t/* We should never fault when copying to a kernel buffer: */\n"
        "\tWARN_ON_FPU(err);\n"
        "\tif (!err)\n\t\tseedbox_canonicalize_task_xstate(fpstate);\n"))
    # A signal frame's XSAVE runs on live registers, so its presence bits
    # follow XINUSE too. Canonicalize them once the kernel has written the frame.
    edit("arch/x86/kernel/fpu/xstate.h", lambda s: replace(
        s,
        "static inline int set_xfeature_in_sigframe(",
        "int seedbox_canonicalize_sigframe_xstate(struct xregs_state __user *buf);\n\n"
        "static inline int set_xfeature_in_sigframe("))
    edit("arch/x86/kernel/fpu/signal.c", lambda s: replace(
        s,
        "\t\tif (!__clear_user(buf_fx, fpstate->user_size))\n"
        "\t\t\tgoto retry;\n\t\treturn false;\n\t}\n",
        "\t\tif (!__clear_user(buf_fx, fpstate->user_size))\n"
        "\t\t\tgoto retry;\n\t\treturn false;\n\t}\n\n"
        "\tif (use_xsave() && seedbox_canonicalize_sigframe_xstate(buf_fx))\n"
        "\t\treturn false;\n"))
    anchor = "\treturn (void *)xsave + xfeature_get_offset(xcomp_bv, xfeature_nr);\n}\n"
    edit("arch/x86/kernel/fpu/xstate.c", lambda s: replace(s, anchor, anchor + """
/* Seedbox: XINUSE may describe initial state as either present or absent.
 * Canonicalize the saved representation without changing register values.
 * Compacted XRSTOR(S) initializes MXCSR when SSE is absent; standard XRSTOR
 * loads MXCSR independently, so leave standard-format SSE state untouched.
 * Signal frames have their own hook below; application XSAVE has none.
 */
void seedbox_canonicalize_task_xstate(struct fpstate *fpstate)
{
	struct xregs_state *xsave = &fpstate->regs.xsave;
	struct fxregs_state *sse = &xsave->i387;
	u64 vectors;
	unsigned int nr;
	void *vector;

	/* x87 is bytes 0-23 and the ST registers of the legacy area; its init
	 * state has no format-dependent restore rule.
	 */
	if (!(xsave->header.xfeatures & XFEATURE_MASK_FP)) {
		sse->cwd = 0x37f;
		sse->swd = 0;
		sse->twd = 0;
		sse->fop = 0;
		sse->rip = 0;
		sse->rdp = 0;
		memset(sse->st_space, 0, sizeof(sse->st_space));
	} else if (sse->cwd == 0x37f && !sse->swd && !sse->twd && !sse->fop &&
		   !sse->rip && !sse->rdp &&
		   !memchr_inv(sse->st_space, 0, sizeof(sse->st_space))) {
		xsave->header.xfeatures &= ~XFEATURE_MASK_FP;
	}

	if ((fpstate->xfeatures & XFEATURE_MASK_SSE) &&
	    (xsave->header.xcomp_bv & XCOMP_BV_COMPACTED_FORMAT)) {
		if (!(xsave->header.xfeatures & XFEATURE_MASK_SSE)) {
			memset(sse->xmm_space, 0, sizeof(sse->xmm_space));
			sse->mxcsr = MXCSR_DEFAULT;
		} else if (sse->mxcsr == MXCSR_DEFAULT &&
			   !memchr_inv(sse->xmm_space, 0, sizeof(sse->xmm_space))) {
			xsave->header.xfeatures &= ~XFEATURE_MASK_SSE;
		}
	}

	/* YMM and the AVX-512 components are initial exactly when zero. */
	vectors = fpstate->xfeatures & (XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512);
	for_each_extended_xfeature(nr, vectors) {
		vector = __raw_xsave_addr(xsave, nr);
		if (!vector)
			continue;
		if (!(xsave->header.xfeatures & BIT_ULL(nr)))
			memset(vector, 0, xstate_sizes[nr]);
		else if (!memchr_inv(vector, 0, xstate_sizes[nr]))
			xsave->header.xfeatures &= ~BIT_ULL(nr);
	}
}

/* Whether @size user bytes at @from are zero, or -EFAULT. */
static int seedbox_user_zero(const void __user *from, unsigned int size)
{
	u64 chunk[8];
	unsigned int n;

	while (size) {
		n = min_t(unsigned int, size, sizeof(chunk));
		if (__copy_from_user(chunk, from, n))
			return -EFAULT;
		if (memchr_inv(chunk, 0, n))
			return 0;
		from += n;
		size -= n;
	}
	return 1;
}

/* Seedbox: a signal frame's standard-format XSAVE writes every requested
 * component, initial ones as their initial bytes, but sets each XSTATE_BV bit
 * from XINUSE. The epilog after this hook marks x87 and SSE present in every
 * frame, and the kernel sets PKRU itself. Every other component XSAVE always
 * writes is initial exactly when its bytes are zero: record it present
 * exactly when it is not. AMX tile configuration and data may be left
 * unwritten when initial, so they keep XINUSE's bits.
 */
int seedbox_canonicalize_sigframe_xstate(struct xregs_state __user *buf)
{
	u64 written = current->thread.fpu.fpstate->user_xfeatures &
		      ~(XFEATURE_MASK_FPSSE | XFEATURE_MASK_PKRU |
			XFEATURE_MASK_SIGFRAME_INITOPT);
	u64 features;
	unsigned int nr;
	int zero;

	if (__get_user(features, &buf->header.xfeatures))
		return -EFAULT;
	for_each_extended_xfeature(nr, written) {
		zero = seedbox_user_zero((void __user *)buf + xstate_offsets[nr],
					 xstate_sizes[nr]);
		if (zero < 0)
			return zero;
		if (zero)
			features &= ~BIT_ULL(nr);
		else
			features |= BIT_ULL(nr);
	}
	return __put_user(features, &buf->header.xfeatures);
}
"""))

    for name, target in [("seedbox.c", "arch/x86/kernel/seedbox.c"),
                         ("seedbox.h", "arch/x86/include/asm/seedbox.h")]:
        if (root / target).exists():
            raise ValueError(f"already patched: {target}")
        edits[target] = (HERE / name).read_text()
    return edits


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--check", action="store_true", help="check anchors without writing")
    args = parser.parse_args()
    edits = changes(args.source)
    for path, content in edits.items():
        if not args.check:
            (args.source / path).write_text(content)
        print(path)


if __name__ == "__main__":
    main()
