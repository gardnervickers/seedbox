"""Add AMD64 translation to the pinned PV kernel only in the opt-in build."""
from pathlib import Path
import shutil
import sys

from base import changes, replace
from sb_text import text_hooks

root = Path(sys.argv[1])
here = Path(__file__).parent
files = changes(root)


def edit(name, old, new, count=1):
    if name not in files:
        files[name] = (root / name).read_text()
    files[name] = replace(files[name], old, new, count)


text_hooks(edit)
edit("arch/x86/entry/vdso/vma.c", "static const struct vm_special_mapping vvar_mapping = {",
     """bool sb_vdso_text(const struct vm_area_struct *vma)
{
	return vma_is_special_mapping(vma, &vdso_mapping);
}

static const struct vm_special_mapping vvar_mapping = {""")
files["arch/x86/include/asm/sb_amd64.h"] = (here / "amd64.h").read_text()
processor = "arch/x86/include/asm/processor.h"
edit(processor, "struct thread_struct {", "#include <asm/sb_amd64.h>\nstruct thread_struct {")
edit(processor, "\t/* Floating point and extended processor state */",
     "\tstruct sb_task sb;\n\t/* Floating point and extended processor state */")
edit("kernel/sys.c", "\tcase PR_SET_PDEATHSIG:", """\tcase SB_ARM_AMD64:
		return sb_arm_amd64(arg2, arg3, arg4 | arg5);
	case SB_AMD64_STATS:
		return sb_amd64_stats(arg2, arg3);
	case PR_SET_PDEATHSIG:""")
edit("fs/binfmt_elf.c", "\tSTART_THREAD(elf_ex, regs, elf_entry, bprm->p);",
     "\tSTART_THREAD(elf_ex, regs, elf_entry, bprm->p);\n"
     "\tcurrent->thread.sb.active = current->thread.sb.period != 0;")
process = "arch/x86/kernel/process.c"
edit(process, "\tdst->thread.fpu.fpstate = NULL;",
     "\tdst->thread.fpu.fpstate = NULL;\n\tdst->thread.sb.cache = NULL;")
edit(process, "\tp->thread.sp = (unsigned long) fork_frame;",
     "\tif (args->fn)\n\t\tp->thread.sb = (struct sb_task){};\n"
     "\tp->thread.sp = (unsigned long) fork_frame;")
edit("kernel/exit.c", "\texit_mm_release(current, mm);",
     "\tsb_amd64_release(mm);\n\texit_mm_release(current, mm);")
edit("fs/exec.c", "\texec_mm_release(tsk, old_mm);",
     "\tsb_amd64_release(old_mm);\n\texec_mm_release(tsk, old_mm);")
edit("kernel/rseq.c", "\tinstruction_pointer_set(regs, (unsigned long)rseq_cs.abort_ip);",
     "\tsb_amd64_transfer();\n\tinstruction_pointer_set(regs, (unsigned long)rseq_cs.abort_ip);")
edit("arch/x86/kernel/signal.c", "\t\thandle_signal(&ksig, regs);",
     "\t\tsb_amd64_transfer();\n\t\thandle_signal(&ksig, regs);")
edit("arch/x86/kernel/signal_64.c", "\tif (restore_signal_shadow_stack())",
     "\tsb_amd64_transfer();\n\tif (restore_signal_shadow_stack())", count=2)

# Normalize before seccomp, ptrace, restart or the ordinary syscall charge.
# The canonical RCX differs from the cache RIP, forcing the IRET return.
entry = "include/linux/entry-common.h"
edit(entry, "\tret = syscall_enter_from_user_mode_work(regs, syscall);",
     "\tif (unlikely(current->thread.sb.cache))\n\t\tsb_user_enter(regs, 2);\n"
     "\tret = syscall_enter_from_user_mode_work(regs, syscall);")
# Every return participates, including the fast path with no pending work.
# Compilation can fault and a payment can queue work. Keep the original
# frame until the final masked check succeeds.
edit(entry, """	ti_work = read_thread_flags();
	if (unlikely(ti_work & EXIT_TO_USER_MODE_WORK))
		ti_work = exit_to_user_mode_loop(regs, ti_work);

	arch_exit_to_user_mode_prepare(regs, ti_work);""",
     """	do {
		ti_work = read_thread_flags();
		if (unlikely(ti_work & EXIT_TO_USER_MODE_WORK))
			ti_work = exit_to_user_mode_loop(regs, ti_work);
	} while (unlikely(current->thread.sb.active && !sb_user_return(regs)));

	arch_exit_to_user_mode_prepare(regs, read_thread_flags());""")
edit("kernel/entry/common.c", """noinstr void irqentry_enter_from_user_mode(struct pt_regs *regs)
{
	enter_from_user_mode(regs);
}""", """noinstr void irqentry_enter_from_user_mode(struct pt_regs *regs)
{
	enter_from_user_mode(regs);
	instrumentation_begin();
	if (unlikely(current->thread.sb.cache))
		sb_user_enter(regs, 0);
	instrumentation_end();
}""")
# #BP saves the instruction *after* INT3. Ordinary exception entries
# (including #UD) point to the faulting instruction itself.
edit("arch/x86/kernel/traps.c",
     "\t\tirqentry_enter_from_user_mode(regs);\n\t\tinstrumentation_begin();\n\t\tdo_int3_user(regs);",
     "\t\tenter_from_user_mode(regs);\n\t\tinstrumentation_begin();\n"
     "\t\tif (!current->thread.sb.cache || !sb_user_enter(regs, 1))\n\t\t\tdo_int3_user(regs);")

# The opt-in translator does not issue a synthetic getpid. Reuse the bounded
# PV price and tick accounting directly, keeping the unmarked ABI intact.
pv = "arch/x86/kernel/seedbox.c"
edit(pv, "void seedbox_syscall_progress(struct pt_regs *regs, int nr)",
     "static void account_progress(int nr, bool progress)")
edit(pv, "if (nr == SEEDBOX_PROGRESS_NR && regs->di == SEEDBOX_PROGRESS_MARK)",
     "if (progress)")
files[pv] += """
void seedbox_syscall_progress(struct pt_regs *regs, int nr)
{
	account_progress(nr, !current->thread.sb.active && nr == SEEDBOX_PROGRESS_NR &&
			 regs->di == SEEDBOX_PROGRESS_MARK);
}

void sb_boundary_charge(void)
{
	account_progress(SEEDBOX_PROGRESS_NR, true);
}
"""
kernel = "arch/x86/kernel/"
files[kernel + "Makefile"] += (
    "\nCFLAGS_amd64.o += -Wall -Wextra -Werror -Wshadow\n"
    "CFLAGS_sb_text.o += -Wall -Wextra -Werror -Wshadow\n"
    "obj-y += amd64.o sb_text.o sb_amd64.o\n"
)
for name in ("amd64.c", "sb_text.c", "sb_text.h", "sb_amd64.o_shipped"):
    shutil.copyfile(here / name, root / kernel / name)
for path, content in files.items():
    (root / path).write_text(content)
