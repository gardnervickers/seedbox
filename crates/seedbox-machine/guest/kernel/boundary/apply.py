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
files["arch/arm64/include/asm/dynamic.h"] = (here / "dynamic.h").read_text()
files["arch/arm64/kernel/boundary.c"] = (here / "boundary.c").read_text()
files["arch/arm64/kernel/dynamic.c"] = (here / "dynamic.c").read_text()
(root / "arch/arm64/kernel/sb_policy.o_shipped").write_bytes((here / "policy.o").read_bytes())
files["arch/arm64/kernel/Makefile"] += "\nobj-y += boundary.o dynamic.o sb_policy.o\n"
edit("arch/arm64/include/asm/processor.h", "struct thread_struct {",
     "#include <asm/boundary.h>\nstruct thread_struct {")
edit("arch/arm64/include/asm/processor.h", "\tstruct cpu_context\tcpu_context;\t/* cpu context */",
     "\tstruct cpu_context\tcpu_context;\n\tstruct sb_boundary boundary;")

# A static map or a user-mode compiler can be armed before exec.
edit("kernel/sys.c", "\tcase PR_SET_PDEATHSIG:", """\tcase SB_ARM_DYNAMIC:
\t\treturn sb_arm_dynamic(arg2, arg3, arg4, arg5);
\tcase SB_STATS:
\t\treturn sb_dynamic_stats(arg2, arg3);
\tcase SB_ARM_EXEC:
\t\treturn sb_boundary_arm(arg2, arg3, arg4 | arg5);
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
process = "arch/arm64/kernel/process.c"
edit(process, "\t*dst = *src;", "\t*dst = *src;\n"
     "\tdst->thread.boundary.dynamic = NULL;\n"
     "\tdst->thread.boundary.runtime = NULL;")
edit(process, "\tptrace_hw_copy_thread(p);",
     "\tif (!args->fn)\n\t\tsb_dynamic_fork(p);\n"
     "\telse\n\t\tp->thread.boundary.active = false;\n\tptrace_hw_copy_thread(p);")
edit(process, "\tfpsimd_release_task(tsk);",
     "\tsb_dynamic_drop(tsk);\n\tfpsimd_release_task(tsk);")
edit("kernel/exit.c", "\texit_mm_release(current, mm);",
     "\tsb_dynamic_release();\n\texit_mm_release(current, mm);")
edit("fs/exec.c", "\texec_mm_release(tsk, old_mm);",
     "\tsb_dynamic_release();\n\texec_mm_release(tsk, old_mm);")
edit("include/linux/mm_types.h", "\t\tstruct rw_semaphore mmap_lock;",
     "\t\tunsigned long sb_generation;\n\t\tbool sb_text_changed;\n"
     "\t\tstruct rw_semaphore mmap_lock;")
lock = "include/linux/mmap_lock.h"
edit(lock, "\tmm_lock_seqcount_init(mm);",
     "\tmm->sb_generation = 1;\n\tmm_lock_seqcount_init(mm);")
# A proof only covers an existing executable VMA. Invalidate before
# modifying it, under mmap_write_lock, even if a later VMA fails. The
# detach path is shared by munmap, MAP_FIXED and mremap. A new mapping
# in an empty range cannot invalidate a proof. Contents are checked
# independently by the dispatcher, including for writable aliases.
# Initial program text and the kernel's vDSO have a stronger proof.
# Revoke it for this mm permanently before any part changes, including
# private writes by a debugger. A fork inherits the parent's revocation.
edit("arch/arm64/kernel/vdso.c", "static int __init vdso_init(void)",
     """bool sb_vdso_text(const struct vm_area_struct *vma)
{
	return vma_is_special_mapping(vma, &aarch64_vdso_maps[AA64_MAP_VDSO]);
}

static int __init vdso_init(void)""")
edit("include/linux/mm.h", "static inline bool vma_is_anonymous(struct vm_area_struct *vma)",
     """bool sb_vdso_text(const struct vm_area_struct *vma);

static inline void sb_revoke_text(struct vm_area_struct *vma)
{
	struct mm_struct *mm = vma->vm_mm;

	if ((vma->vm_start < mm->end_code && vma->vm_end > mm->start_code) ||
	    sb_vdso_text(vma))
		WRITE_ONCE(mm->sb_text_changed, true);
}

static inline bool vma_is_anonymous(struct vm_area_struct *vma)""")
edit("mm/gup.c", "\t\t/* hugetlb does not support FOLL_FORCE|FOLL_WRITE. */",
     "\t\tsb_revoke_text(vma);\n"
     "\t\t\t/* hugetlb does not support FOLL_FORCE|FOLL_WRITE. */")
edit("mm/mprotect.c", "\tvma = vma_modify_flags(vmi, *pprev, vma, start, end, newflags);",
     "\tsb_revoke_text(vma);\n\tif (oldflags & VM_EXEC)\n\t\tmm->sb_generation++;\n"
     "\tvma = vma_modify_flags(vmi, *pprev, vma, start, end, newflags);")
edit("mm/vma.c", "\tvma_start_write(next);\n\t\tmas_set(mas_detach, vms->vma_count++);",
     "\tsb_revoke_text(next);\n\t\tif (next->vm_flags & VM_EXEC)\n"
     "\t\t\tnext->vm_mm->sb_generation++;\n"
     "\t\tvma_start_write(next);\n\t\tmas_set(mas_detach, vms->vma_count++);")
edit("kernel/rseq.c", "\tinstruction_pointer_set(regs, (unsigned long)rseq_cs.abort_ip);",
     "\tsb_dynamic_transfer();\n\tinstruction_pointer_set(regs, (unsigned long)rseq_cs.abort_ip);")
signal = "arch/arm64/kernel/signal.c"
edit(signal, "\tif (restore_sigframe(regs, frame, &ua_state))",
     "\tsb_dynamic_transfer();\n\tif (restore_sigframe(regs, frame, &ua_state))")
edit(signal, "\t\thandle_signal(&ksig, regs);",
     "\t\tsb_dynamic_transfer();\n\t\thandle_signal(&ksig, regs);")

# SVC and private BRK processing may fault or schedule. The final two
# hooks run with IRQs masked and touch only this task and its register frame.
entry = "arch/arm64/kernel/entry-common.c"
edit(entry, "\tdo_el0_svc(regs);", "\tsb_boundary_syscall(regs);\n\tdo_el0_svc(regs);")
edit(entry, "\tdo_el0_brk64(esr, regs);",
     "\tif (!sb_boundary_break(regs, esr)) {\n"
     "\t\tsb_boundary_recover(regs);\n\t\tdo_el0_brk64(esr, regs);\n\t}")
edit(entry, "\tflags = read_thread_flags();\n\tif (unlikely(flags & _TIF_WORK_MASK))",
     "\tif (unlikely(current->thread.boundary.active && !current->thread.boundary.dynamic)) {\n"
     "\t\tlocal_irq_enable();\n\t\tsb_dynamic_prepare();\n\t\tlocal_irq_disable();\n\t}\n"
     "\tsb_boundary_recover(regs);\n\tflags = read_thread_flags();\n"
     "\tif (unlikely(flags & _TIF_WORK_MASK))")
edit(entry, "\t\tdo_notify_resume(regs, flags);",
     "\t\tdo_notify_resume(regs, flags);\n\tsb_boundary_return(regs);")
# Preserve the original PC in the synchronous fault record as well as ucontext.
edit("arch/arm64/kernel/traps.c", "out_err:\n\tforce_signal_inject(SIGILL, ILL_ILLOPC, regs->pc, 0);",
     "out_err:\n\tsb_boundary_recover(regs);\n"
     "\tforce_signal_inject(SIGILL, ILL_ILLOPC, regs->pc, 0);")
# Linux rewinds to the copy/set prologue using application instruction sizes.
edit("arch/arm64/kernel/traps.c", "\tarm64_mops_reset_regs(&regs->user_regs, esr);",
     "\tsb_boundary_recover(regs);\n\tarm64_mops_reset_regs(&regs->user_regs, esr);")
# A successful fast clock read returns directly to the instruction after
# SVC with the same GPRs and a new exclusive epoch. The dynamic gate has
# an explicit successor there. The static proof still needs full entry.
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
     "if (!current->thread.boundary.base && !current->thread.boundary.active && regs->regs[7] == SEEDBOX_TRANSLATOR_MARK)")
files[pv] += """
void seedbox_syscall_progress(struct pt_regs *regs, unsigned int scno)
{
\tbool progress = !current->thread.boundary.base && !current->thread.boundary.active &&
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
