"""Apply the test-only transition hooks to the normal ARM64 PV kernel."""
from pathlib import Path
import sys

from base import changes, replace

root = Path(sys.argv[1])
here = Path(__file__).parent
files = changes(root)


def edit(name, old, new):
    if name not in files:
        files[name] = (root / name).read_text()
    files[name] = replace(files[name], old, new)


files["arch/arm64/include/asm/boundary.h"] = (here / "boundary.h").read_text()
files["arch/arm64/kernel/boundary.c"] = (here / "boundary.c").read_text()
files["arch/arm64/kernel/Makefile"] += "\nobj-y += boundary.o\n"
edit("arch/arm64/include/asm/processor.h", "struct thread_struct {",
     "#include <asm/boundary.h>\nstruct thread_struct {")
edit("arch/arm64/include/asm/processor.h", "\tstruct cpu_context\tcpu_context;\t/* cpu context */",
     "\tstruct cpu_context\tcpu_context;\n\tstruct sb_boundary boundary;")

# The parent arms a static ELF before exec. The kernel stores only values in
# thread_struct, so clone copies state without sharing a slot or owning a page.
edit("kernel/sys.c", "\tcase PR_SET_PDEATHSIG:", """\tcase SB_ARM_EXEC:
\t\treturn sb_boundary_arm(arg2 | arg3 | arg4 | arg5);
\tcase SB_CHARGES:
\t\treturn me->thread.boundary.base ? me->thread.boundary.charges : -EINVAL;
\tcase SB_REDIRECTS:
\t\treturn me->thread.boundary.base ? me->thread.boundary.redirects : -EINVAL;
\tcase PR_SET_PDEATHSIG:""")
edit("fs/binfmt_elf.c", "\tSTART_THREAD(elf_ex, regs, elf_entry, bprm->p);\n\tretval = 0;",
     "\tSTART_THREAD(elf_ex, regs, elf_entry, bprm->p);\n\tretval = sb_boundary_exec(regs->pc);")
edit("arch/arm64/kernel/process.c", "\tfpsimd_flush_task_state(p);\n\n\tptrauth_thread_init_kernel(p);",
     "\tfpsimd_flush_task_state(p);\n\tp->thread.boundary.charges = 0;\n"
     "\tp->thread.boundary.redirects = 0;\n\n\tptrauth_thread_init_kernel(p);")

# SVC and private BRK processing may fault or schedule. The final two
# hooks run with IRQs masked and touch only this task and its register frame.
entry = "arch/arm64/kernel/entry-common.c"
edit(entry, "\tdo_el0_svc(regs);", "\tsb_boundary_syscall(regs);\n\tdo_el0_svc(regs);")
edit(entry, "\tdo_el0_brk64(esr, regs);",
     "\tif (!sb_boundary_break(regs, esr))\n\t\tdo_el0_brk64(esr, regs);")
edit(entry, "\tflags = read_thread_flags();\n\tif (unlikely(flags & _TIF_WORK_MASK))",
     "\tsb_boundary_recover(regs);\n\tflags = read_thread_flags();\n"
     "\tif (unlikely(flags & _TIF_WORK_MASK))")
edit(entry, "\t\tdo_notify_resume(regs, flags);",
     "\t\tdo_notify_resume(regs, flags);\n\tsb_boundary_return(regs);")
# Preserve the original PC in the synchronous fault record as well as ucontext.
edit("arch/arm64/kernel/traps.c", "out_err:\n\tforce_signal_inject(SIGILL, ILL_ILLOPC, regs->pc, 0);",
     "out_err:\n\tsb_boundary_recover(regs);\n"
     "\tforce_signal_inject(SIGILL, ILL_ILLOPC, regs->pc, 0);")
edit("arch/arm64/kernel/seedbox_fast.c", "\tif (unlikely(!epoch))",
     "\tif (unlikely(current->thread.boundary.base || !epoch))")

# Keep the bounded charge, CPU accounting and draw shared with the PV kernel.
pv = "arch/arm64/kernel/seedbox.c"
progress = "void seedbox_syscall_progress(struct pt_regs *regs, unsigned int scno)"
edit(pv, progress, """static void account_progress(struct pt_regs *regs, unsigned int scno,
\t\t\t     bool progress)""")
edit(pv, "if (scno == SEEDBOX_PROGRESS_NR && regs->regs[0] == SEEDBOX_PROGRESS_MARK)",
     "if (progress)")
edit(pv, "if (regs->regs[7] == SEEDBOX_TRANSLATOR_MARK)",
     "if (!current->thread.boundary.base && regs->regs[7] == SEEDBOX_TRANSLATOR_MARK)")
files[pv] += """
void seedbox_syscall_progress(struct pt_regs *regs, unsigned int scno)
{
\tbool progress = !current->thread.boundary.base &&
\t\tscno == SEEDBOX_PROGRESS_NR && regs->regs[0] == SEEDBOX_PROGRESS_MARK;

\taccount_progress(regs, scno, progress);
}

void sb_boundary_charge(struct pt_regs *regs)
{
\taccount_progress(regs, SEEDBOX_PROGRESS_NR, true);
}
"""
for path, content in files.items():
    (root / path).write_text(content)
