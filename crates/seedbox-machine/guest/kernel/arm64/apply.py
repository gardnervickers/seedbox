#!/usr/bin/env python3
"""Apply narrowly checked edits to pristine Linux 6.12.112; fail on drift/reapply.

This is an experimental dedicated guest kernel, not a general Linux patch.
"""
import argparse
from pathlib import Path
import re

HERE = Path(__file__).resolve().parent

def replace(text, old, new, count=1):
    if text.count(old) != count:
        raise ValueError(f"expected {count} occurrences of {old!r}, found {text.count(old)}")
    return text.replace(old, new)

def body(text, name, replacement):
    matches = list(re.finditer(r"\b" + re.escape(name) + r"\([^;{}]*\)\s*\{", text))
    if len(matches) != 1:
        raise ValueError(f"expected one definition of {name}, found {len(matches)}")
    start = matches[0].end()
    depth, end = 1, start
    while depth:
        if text[end] == "{": depth += 1
        if text[end] == "}": depth -= 1
        end += 1
    return text[:start] + "\n" + replacement + "\n" + text[end-1:]

def counter_access(text):
    # Exec calls do_set_tsc_mode(PR_TSC_ENABLE); context switches and prctl
    # also reach this helper. Preserve the task's SIGSEGV policy in traps.c,
    # but never let PR_TSC_ENABLE bypass the PV trap handler to host time.
    return replace(text,
        "\t\tsysreg_clear_set(cntkctl_el1, 0, ARCH_TIMER_USR_VCT_ACCESS_EN);",
        "\t\t/* Seedbox: PR_TSC_ENABLE means PV emulation, not hardware access. */\n"
        "\t\tsysreg_clear_set(cntkctl_el1, ARCH_TIMER_USR_VCT_ACCESS_EN, 0);")

def permanent_halt(text):
    # Linux halts by spinning with interrupts masked: no PV clock read, WFI or
    # interrupt can ever end that loop, so execution could never reach its
    # bound. A deliberate halt is permanent, like power-off; use the existing
    # PSCI SYSTEM_OFF primitive. The spin remains only as an unreachable fallback.
    return body(text, "machine_halt",
        "\tlocal_irq_disable();\n\tsmp_send_stop();\n"
        "\t/* Seedbox: a permanent halt is reported as power-off. */\n"
        "\tdo_kernel_power_off();\n\twhile (1);")

def futex_retries(text):
    # With one guest CPU and PREEMPT_NONE, exclusive-store failures cannot
    # represent contention from another guest task. Retry host-induced failures
    # locally instead of exposing -EAGAIN and its cond_resched/PV clock path.
    text = replace(text,
        "#define FUTEX_MAX_LOOPS\t128 /* What's the largest number you can think of? */\n\n",
        "/* Seedbox retries host-induced exclusive failures on its single guest CPU. */\n\n")
    text = replace(text,
        "\tunsigned int loops = FUTEX_MAX_LOOPS;\t\t\t\t\\\n"
        "\t\t\t\t\t\t\t\t\t\\\n", "")
    text = replace(text,
        '"\tcbz\t%w0, 3f\\n"\t\t\t\t\t\t\\\n'
        '"\tsub\t%w4, %w4, %w0\\n"\t\t\t\t\t\\\n'
        '"\tcbnz\t%w4, 1b\\n"\t\t\t\t\t\t\\\n'
        '"\tmov\t%w0, %w6\\n"\t\t\t\t\t\t\\\n',
        '"\tcbnz\t%w0, 1b\\n"\t\t\t\t\t\t\\\n')
    text = replace(text,
        '\t: "=&r" (ret), "=&r" (oldval), "+Q" (*uaddr), "=&r" (tmp),\t\\\n'
        '\t  "+r" (loops)\t\t\t\t\t\t\t\\\n'
        '\t: "r" (oparg), "Ir" (-EAGAIN)\t\t\t\t\t\\\n',
        '\t: "=&r" (ret), "=&r" (oldval), "+Q" (*uaddr), "=&r" (tmp)\t\\\n'
        '\t: "r" (oparg)\t\t\t\t\t\t\t\\\n')
    for instruction in ["mov\t%w3, %w5", "add\t%w3, %w1, %w5",
                        "orr\t%w3, %w1, %w5", "and\t%w3, %w1, %w5",
                        "eor\t%w3, %w1, %w5"]:
        text = replace(text, instruction, instruction.replace("%w5", "%w4"))
    text = replace(text, "\tunsigned int loops = FUTEX_MAX_LOOPS;\n", "")
    text = replace(text, '"\tsub\t%w3, %w1, %w5\\n"',
                   '"\tsub\t%w3, %w1, %w4\\n"')
    text = replace(text,
        '"2:\tstlxr\t%w3, %w6, %2\\n"\n'
        '"\tcbz\t%w3, 3f\\n"\n'
        '"\tsub\t%w4, %w4, %w3\\n"\n'
        '"\tcbnz\t%w4, 1b\\n"\n'
        '"\tmov\t%w0, %w7\\n"\n',
        '"2:\tstlxr\t%w3, %w5, %2\\n"\n'
        '"\tcbnz\t%w3, 1b\\n"\n')
    return replace(text,
        '\t: "+r" (ret), "=&r" (val), "+Q" (*uaddr), "=&r" (tmp), "+r" (loops)\n'
        '\t: "r" (oldval), "r" (newval), "Ir" (-EAGAIN)\n',
        '\t: "+r" (ret), "=&r" (val), "+Q" (*uaddr), "=&r" (tmp)\n'
        '\t: "r" (oldval), "r" (newval)\n')

# The readers' arithmetic (ktime_get_real_ts64, ktime_get_ts64,
# ktime_get_raw_ts64, ktime_get_boottime) for a cycle value the EL0 fast path
# has claimed, statement for statement, in .seedbox.text so timekeeping.o's
# own code and every kernel address stay as they are (no new callers of its
# static helpers, no jump tables, no data). One CPU with IRQs masked: no
# timekeeping update can be in progress. TIME_NS is off, so the posix clocks'
# namespace offsets are nil.
FAST_TIMESPEC = """
/* Seedbox: see arch/arm64/kernel/seedbox_fast.c. */
#include <asm/seedbox.h>

static __always_inline u64 seedbox_cycles_to_ns(const struct tk_read_base *tkr, u64 cycles)
{
	u64 mask = tkr->mask, delta = (cycles - tkr->cycle_last) & mask;

	if (unlikely(delta > tkr->clock->max_cycles)) {
		if (delta & ~(mask >> 1))
			return tkr->xtime_nsec >> tkr->shift;
		return delta_to_ns_safe(tkr, delta);
	}
	return ((delta * tkr->mult) + tkr->xtime_nsec) >> tkr->shift;
}

__section(".seedbox.text") noinline
bool __efistub_seedbox_fast_timespec(int which, u64 cycles, struct timespec64 *ts)
{
	struct timekeeper *tk = &tk_core.timekeeper;
	struct timespec64 tomono;
	ktime_t base;
	u64 nsecs;

	/* Only the PV clocksource (rating 500; jiffies is 1) reads seedbox_read(). */
	if (unlikely(timekeeping_suspended) || (raw_read_seqcount(&tk_core.seq) & 1) ||
	    tk->tkr_mono.clock != tk->tkr_raw.clock || tk->tkr_mono.clock->rating != 500)
		return false;
	if (which == CLOCK_REALTIME) {
		ts->tv_sec = tk->xtime_sec;
		nsecs = seedbox_cycles_to_ns(&tk->tkr_mono, cycles);
		ts->tv_nsec = 0;
		timespec64_add_ns(ts, nsecs);
		return true;
	}
	if (which == CLOCK_MONOTONIC) {
		ts->tv_sec = tk->xtime_sec;
		nsecs = seedbox_cycles_to_ns(&tk->tkr_mono, cycles);
		tomono = tk->wall_to_monotonic;
		ts->tv_sec += tomono.tv_sec;
		ts->tv_nsec = 0;
		timespec64_add_ns(ts, nsecs + tomono.tv_nsec);
		return true;
	}
	if (which == CLOCK_MONOTONIC_RAW) {
		ts->tv_sec = tk->raw_sec;
		nsecs = seedbox_cycles_to_ns(&tk->tkr_raw, cycles);
		ts->tv_nsec = 0;
		timespec64_add_ns(ts, nsecs);
		return true;
	}
	if (which == CLOCK_BOOTTIME) {
		base = ktime_add(tk->tkr_mono.base, tk->offs_boot);
		nsecs = seedbox_cycles_to_ns(&tk->tkr_mono, cycles);
		*ts = ktime_to_timespec64(ktime_add_ns(base, nsecs));
		return true;
	}
	return false;
}
"""

# A NIC transmit notify that nothing would interrupt or stop the guest at is
# logged in the PV page (seedbox.c) instead of trapping; the worker reads the
# log at the guest's next exit (worker/mod.rs). It traps as before when the
# guest wants transmit interrupts (the completion would raise one at the
# notify) or would leave 64 or more chains outstanding. The trap is
# vm_notify's own store, so a trapped notify takes its interrupts at the same
# address as before. Like the clock fast path: in .seedbox.text under a name
# kallsyms leaves out, reached through the queue's notify pointer, and
# calling vm_notify only indirectly, so no existing kernel address moves.
SEEDBOX_VM_NOTIFY = """
/* Seedbox: see arch/arm64/kernel/seedbox.c (__efistub_seedbox_log_transmit). */
#include <uapi/linux/virtio_ids.h>
#include <asm/seedbox.h>

__section(".seedbox.text") noinline
bool __efistub_seedbox_vm_notify(struct virtqueue *vq)
{
	bool (*notify)(struct virtqueue *vq) = vm_notify;
	struct virtio_device *vdev = vq->vdev;
	const struct vring *vring;
	u16 avail;

	if (vq->index == 1 && vdev->id.device == VIRTIO_ID_NET) {
		vring = virtqueue_get_vring(vq);
		avail = virtio16_to_cpu(vdev, READ_ONCE(vring->avail->idx));
		if ((virtio16_to_cpu(vdev, READ_ONCE(vring->avail->flags)) &
		     VRING_AVAIL_F_NO_INTERRUPT) &&
		    (u16)(avail - virtio16_to_cpu(vdev, READ_ONCE(vring->used->idx))) < 64 &&
		    __efistub_seedbox_log_transmit(avail))
			return true;
	}
	/* No direct caller that could change how vm_notify is compiled or placed. */
	OPTIMIZER_HIDE_VAR(notify);
	return notify(vq);
}
"""

def virtio_mmio(text):
    # The worker's virtio devices raise only used-ring interrupts, on
    # edge-triggered lines, and the worker acknowledges each at the guest's
    # next exit. The handler has no status to read and nothing to acknowledge:
    # no trapped access per interrupt.
    text = replace(text,
        "\tstatus = readl(vm_dev->base + VIRTIO_MMIO_INTERRUPT_STATUS);\n"
        "\twritel(status, vm_dev->base + VIRTIO_MMIO_INTERRUPT_ACK);\n",
        "\tstatus = VIRTIO_MMIO_INT_VRING;\n")
    # Every queue's notify goes through SEEDBOX_VM_NOTIFY, appended whole. Its
    # declaration shares the notify pointer's line: a line added would
    # renumber the __LINE__-named initcall symbol.
    text = replace(text,
        "\tbool (*notify)(struct virtqueue *vq);\n",
        "\tbool (*notify)(struct virtqueue *vq), __efistub_seedbox_vm_notify(struct virtqueue *vq);\n")
    text = replace(text, "\t\tnotify = vm_notify;\n", "\t\tnotify = __efistub_seedbox_vm_notify;\n")
    return text + SEEDBOX_VM_NOTIFY

def fast_vector(text):
    # The EL0 64-bit synchronous vector branches to the clock fast path
    # (seedbox_vector.S) instead of el0t_64_sync: a copy of kernel_ventry with
    # only that branch target changed, so the vector table keeps its bytes but
    # one instruction. The new symbols carry the __efistub_ prefix, which
    # scripts/mksysmap drops, so kallsyms (kernel rodata) is unchanged too.
    start = text.index("\t.macro kernel_ventry, el:req, ht:req, regsize:req, label:req\n")
    end = text.index("\t.endm\n", start) + len("\t.endm\n")
    macro = text[start:end]
    branch = "\tb\tel\\el\\ht\\()_\\regsize\\()_\\label\n"
    if macro.count(branch) != 2:
        raise ValueError("kernel_ventry branch drift")
    copy = macro.replace("kernel_ventry,", "seedbox_kernel_ventry,").replace(
        branch, "\tb\t__efistub_seedbox_el0t_64_sync_fast\n")
    text = text[:end] + "\n" + copy + text[end:]
    text = replace(text, "\tkernel_ventry\t0, t, 64, sync\t\t// Synchronous 64-bit EL0\n",
                   "\tseedbox_kernel_ventry\t0, t, 64, sync\t// Synchronous 64-bit EL0 (seedbox_vector.S)\n")
    return replace(text, "\tentry_handler\t0, t, 64, sync\n",
                   "\tentry_handler\t0, t, 64, sync\n"
                   "\t.globl\t__efistub_seedbox_el0t_64_sync\t// seedbox_vector.S falls back here\n"
                   "\t.set\t__efistub_seedbox_el0t_64_sync, el0t_64_sync\n")

def changes(root):
    edits = {}
    def edit(path, fn):
        edits[path] = fn((root / path).read_text())
    edit("arch/arm64/Kconfig", lambda s: replace(s, "\tselect ARM_ARCH_TIMER\n", "\t# Seedbox uses its dedicated PV clocksource.\n"))
    # Spinning for a lock's owner cannot help on one processor: the owner is not
    # running. It is also where the clock would crawl to the next tick, one
    # relaxation at a time, before a task the lock was handed to could run.
    def owner_spinning(s):
        for lock, indent in [("MUTEX", "\t"), ("RWSEM", "       ")]:
            symbol = f"config {lock}_SPIN_ON_OWNER\n{indent}def_bool "
            s = replace(s, symbol + "y\n", symbol + "n\n")
        return s
    edit("kernel/Kconfig.locks", owner_spinning)
    edit("arch/arm64/kernel/Makefile", lambda s: s + "\n# Dedicated deterministic guest input.\nobj-y += seedbox.o\n# EL0 clock fast path, linked after it (code only in .seedbox.text).\nobj-y += seedbox_vector.o seedbox_fast.o\n")
    def time(s):
        s = replace(s, "#include <asm/paravirt.h>", "#include <asm/paravirt.h>\n#include <asm/seedbox.h>")
        return body(s, "time_init", "\tof_clk_init(NULL);\n\tseedbox_time_init();\n\ttick_setup_hrtimer_broadcast();\n\tlpj_fine = 1000000000UL / HZ;")
    edit("arch/arm64/kernel/time.c", time)
    edit("drivers/virtio/virtio_mmio.c", virtio_mmio)
    edit("arch/arm64/kernel/process.c", lambda s: permanent_halt(counter_access(s)))
    edit("arch/arm64/include/asm/futex.h", futex_retries)
    # Guest time advances only in the kernel, so every tick interrupts EL1 and
    # tick accounting would charge translated compute as system time. Count a
    # tick that interrupts a progress charge as user time. Only the accounting
    # changes: RCU and the scheduler still see the interrupted kernel mode.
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
    # Every return to EL0 crosses a guest exception/scheduling boundary, unlike
    # a host-only interruption. Publish its epoch and clear the physical
    # reservation before restoring user x0/x1; EL1 returns do not publish one.
    # Keep the restore instructions in the anchor so source drift fails closed.
    # The EL0 64-bit synchronous vector tries the clock fast path first
    # (seedbox_vector.S). The vector keeps its size: only its branch target
    # changes, and el0t_64_sync is exported for the fall-back.
    edit("arch/arm64/kernel/entry.S", lambda s: replace(fast_vector(s),
        "\tmsr\telr_el1, x21\t\t\t// set up the return data\n"
        "\tmsr\tspsr_el1, x22\n"
        "\tldp\tx0, x1, [sp, #16 * 0]\n",
        "\t.if \\el == 0\n"
        "\tadrp\tx0, seedbox_exclusive_epoch\n"
        "\tadd\tx0, x0, :lo12:seedbox_exclusive_epoch\n"
        "\tldr\tx0, [x0]\n"
        "\tldr\tx1, [x0]\n"
        "\tadd\tx1, x1, #1\n"
        "\tstr\tx1, [x0]\n"
        "\tmsr\ttpidrro_el0, x1\n"
        "\tclrex\n"
        "\t.endif\n"
        "\tmsr\telr_el1, x21\t\t\t// set up the return data\n"
        "\tmsr\tspsr_el1, x22\n"
        "\tldp\tx0, x1, [sp, #16 * 0]\n"))
    # The fast path's code goes in the padding before the 64K-aligned end of
    # text, so no existing kernel address moves.
    edit("arch/arm64/kernel/vmlinux.lds.S", lambda s: replace(s,
        "\t\t\tHYPERVISOR_TEXT\n\t\t\t*(.gnu.warning)\n",
        "\t\t\tHYPERVISOR_TEXT\n\t\t\t*(.seedbox.text)\n\t\t\t*(.gnu.warning)\n"))
    def timekeeping(s):
        # Appended whole, include and all: a line added above would renumber
        # __LINE__-named initcall symbols and change kallsyms.
        return s + FAST_TIMESPEC
    edit("kernel/time/timekeeping.c", timekeeping)
    def syscall(s):
        s = replace(s, "#include <asm/syscall.h>",
                    "#include <asm/syscall.h>\n#include <asm/seedbox.h>")
        return replace(s, "\tadd_random_kstack_offset();",
                       "\tseedbox_syscall_progress(scno);\n\tadd_random_kstack_offset();")
    edit("arch/arm64/kernel/syscall.c", syscall)

    def generic_timer(s):
        # The driver is off; still route all generic helpers to PV (traps etc.).
        start = s.index("#else", s.index("#ifdef CONFIG_ARM_ARCH_TIMER"))
        s = s[:start] + replace(s[start:], "#else\n", "#else\n#include <asm/seedbox.h>\n", 1)
        s = body(s, "arch_timer_get_rate", "\treturn 1000000000U;")
        return body(s, "arch_timer_read_counter", "\treturn seedbox_read();")
    edit("include/clocksource/arm_arch_timer.h", generic_timer)
    def arch_timer(s):
        s = replace(s, "#include <asm/barrier.h>", "#include <asm/barrier.h>\n#include <asm/seedbox.h>")
        for name in ["arch_timer_read_cntpct_el0", "arch_timer_read_cntvct_el0", "__arch_counter_get_cntpct_stable", "__arch_counter_get_cntpct", "__arch_counter_get_cntvct_stable", "__arch_counter_get_cntvct"]:
            s = body(s, name, "\treturn seedbox_read();")
        return body(s, "arch_timer_get_cntfrq", "\treturn 1000000000U;")
    edit("arch/arm64/include/asm/arch_timer.h", arch_timer)
    # The generic CPU feature-register switch also reads CNTFRQ directly.
    # Keep it consistent with cpuinfo and the PV timer, including in dead code
    # that the mandatory vmlinux instruction audit still inspects.
    def cpufeature(s):
        s = replace(s, "#include <asm/cpu.h>",
                    "#include <asm/arch_timer.h>\n#include <asm/cpu.h>")
        return replace(s, "\tread_sysreg_case(SYS_CNTFRQ_EL0);",
                       "\tcase SYS_CNTFRQ_EL0:\n\t\treturn arch_timer_get_cntfrq();")
    edit("arch/arm64/kernel/cpufeature.c", cpufeature)
    # Kernel relaxation loops make bounded PV progress even without a syscall
    # or clock read. The vDSO and the early position-independent code keep the
    # raw instruction.
    def relax(s):
        guard = "#if !defined(BUILD_VDSO) && !defined(__DISABLE_EXPORTS)\n"
        s = replace(s, "static inline void cpu_relax(void)\n",
                    guard + "extern void seedbox_cpu_relax(void);\n#endif\n\n"
                    "static inline void cpu_relax(void)\n")
        return replace(s, '\tasm volatile("yield" ::: "memory");\n',
                       '\tasm volatile("yield" ::: "memory");\n' + guard + "\tseedbox_cpu_relax();\n#endif\n")
    edit("arch/arm64/include/asm/vdso/processor.h", relax)
    def delay(s):
        s = body(s, "__delay_cycles", "\treturn seedbox_read();")
        return body(s, "__delay", "\tcycles_t start = __delay_cycles();\n\twhile ((__delay_cycles() - start) < cycles)\n\t\tcpu_relax();")
    edit("arch/arm64/lib/delay.c", delay)
    # The root is ramfs, and the boot archive page-aligns large files' data:
    # make those initrd pages the files' pages instead of copying them, and
    # free the rest without the 0xcc fill (initramfs_adopt.c). It is inlined
    # into __init code and adds no symbol, so no address of kernel text or
    # data moves.
    def initramfs(s):
        s = replace(s, "static int __initdata do_retain_initrd;\n\n", "")
        s = replace(s, "static int __init do_copy(void)\n{\n\tif (byte_count >= body_len) {\n",
            (HERE / "initramfs_adopt.c").read_text() +
            "static int __init do_copy(void)\n{\n\tif (byte_count >= body_len) {\n"
            "\t\t/* Seedbox: a page-aligned file's whole pages stay where they lie. */\n"
            "\t\twhile (body_len >= PAGE_SIZE && seedbox_adopt()) {\n"
            "\t\t\twfile_pos += PAGE_SIZE;\n\t\t\tbody_len -= PAGE_SIZE;\n\t\t\teat(PAGE_SIZE);\n\t\t}\n")
        return replace(s,
            "\tfree_reserved_area((void *)start, (void *)end, POISON_FREE_INITMEM,\n\t\t\t\"initrd\");\n",
            "\tseedbox_free_initrd(start, end);\n")
    edit("init/initramfs.c", initramfs)
    edit("arch/arm64/kernel/idle.c", lambda s: replace(replace(s, "#include <asm/sysreg.h>", "#include <asm/sysreg.h>\n#include <asm/seedbox.h>"), "\twfi();", "\tseedbox_idle();"))
    def traps(s):
        # CNTVCT/CNTVCTSS already use arch_timer_read_counter(), now PV.
        # CNTPCT/CNTPCTSS need explicit handlers as well (op2 1 / 5).
        old = "static const struct sys64_hook sys64_hooks[] = {"
        new = old + """
	{
		.esr_mask = ESR_ELx_SYS64_ISS_SYS_OP_MASK,
		.esr_val = ESR_ELx_SYS64_ISS_SYS_CNTVCT ^ (3UL << 17),
		.handler = cntvct_read_handler,
	},
	{
		.esr_mask = ESR_ELx_SYS64_ISS_SYS_OP_MASK,
		.esr_val = ESR_ELx_SYS64_ISS_SYS_CNTVCTSS ^ (3UL << 17),
		.handler = cntvct_read_handler,
	},"""
        return replace(s, old, new)
    edit("arch/arm64/kernel/traps.c", traps)
    # Force all vDSO clock requests through syscalls, including coarse clocks;
    # remove even unreachable counter instructions from the vDSO image.
    edit("arch/arm64/include/asm/vdso/gettimeofday.h", lambda s: body(s, "__arch_get_hw_counter", "\treturn 0; /* seedbox: only syscall clock reads */"))
    def vdso(s):
        s = replace(s, "__cvdso_clock_gettime(clock, ts)", "clock_gettime_fallback(clock, ts)")
        s = replace(s, "__cvdso_gettimeofday(tv, tz)", "gettimeofday_fallback(tv, tz)")
        return replace(s, "__cvdso_clock_getres(clock_id, res)", "clock_getres_fallback(clock_id, res)")
    edit("arch/arm64/kernel/vdso/vgettimeofday.c", vdso)
    def rng(s):
        for name in ["smccc_probe_trng", "__arm64_rndr", "__arm64_rndrrs", "__cpu_has_rng", "__early_cpu_has_rndr"]:
            s = body(s, name, "\treturn false; /* seedbox: entropy comes from seeded FDT */")
        for name in ["arch_get_random_longs", "arch_get_random_seed_longs"]:
            s = body(s, name, "\treturn 0; /* no host RNDR or firmware RNG */")
        return s
    edit("arch/arm64/include/asm/archrandom.h", rng)
    def fork_page_tables(s):
        # A forked child runs its parent's text and data before it execs or
        # exits. Two of fork's choices make most of the faults that takes:
        # - Fork copies no page tables for file mappings without anonymous
        #   pages, so the child faults executable text back in, one 64 KiB
        #   fault-around block at a time. Copy executable mappings' entries.
        # - Fork marks every copied entry old, and this guest manages the access
        #   flag in software (no ARM64_HW_AFDBM, whose walker updates may be
        #   speculative), so the child's first touch of each page faults. Keep
        #   copied entries young; the guest has no swap to age pages for.
        s = replace(s,
            "\tif (src_vma->anon_vma)\n\t\treturn true;\n\n\t/*\n\t * Don't copy ptes where a page fault will fill them correctly.",
            "\tif (src_vma->anon_vma)\n\t\treturn true;\n\n"
            "\t/* Seedbox: the child runs executable text; copy it, don't refault it. */\n"
            "\tif (src_vma->vm_flags & VM_EXEC)\n\t\treturn true;\n\n\t/*\n\t * Don't copy ptes where a page fault will fill them correctly.")
        return replace(s, "\t\tpte = pte_mkclean(pte);\n\tpte = pte_mkold(pte);\n",
                       "\t\tpte = pte_mkclean(pte);\n\t/* Seedbox: keep copied entries young; the access flag is software-managed. */\n")
    edit("mm/memory.c", fork_page_tables)
    for name in ["seedbox.c", "seedbox.h", "seedbox_fast.c", "seedbox_vector.S"]:
        target = "arch/arm64/" + ("include/asm/" if name.endswith(".h") else "kernel/") + name
        if (root / target).exists(): raise ValueError(f"already patched: {target}")
        edits[target] = (HERE / name).read_text()
    return edits

def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("source", type=Path)
    p.add_argument("--check", action="store_true", help="check anchors without writing")
    args = p.parse_args()
    edits = changes(args.source)
    for path, content in edits.items():
        if not args.check: (args.source / path).write_text(content)
        print(path)
if __name__ == "__main__": main()
