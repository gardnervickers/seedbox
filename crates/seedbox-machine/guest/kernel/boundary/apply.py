"""Apply the test-only transition hooks to the normal ARM64 PV kernel."""
from pathlib import Path
import sys

from base import changes, replace

root = Path(sys.argv[1])
here = Path(__file__).parent
files = changes(root)


def edit(name, old, new, count=1):
    if name not in files:
        files[name] = (root / name).read_text()
    files[name] = replace(files[name], old, new, count)


files["arch/arm64/include/asm/boundary.h"] = (here / "boundary.h").read_text()
files["arch/arm64/include/asm/dynamic.h"] = (here / "dynamic.h").read_text()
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
\t\treturn me->thread.boundary.probe.base ? me->thread.boundary.probe.charges : -EINVAL;
\tcase SB_REDIRECTS:
\t\treturn me->thread.boundary.probe.base ? me->thread.boundary.probe.redirects : -EINVAL;
\tcase PR_SET_PDEATHSIG:""")
edit("fs/binfmt_elf.c", "\tSTART_THREAD(elf_ex, regs, elf_entry, bprm->p);\n\tretval = 0;",
     "\tSTART_THREAD(elf_ex, regs, elf_entry, bprm->p);\n\tretval = sb_boundary_exec(regs->pc);")
process = "arch/arm64/kernel/process.c"
edit(process, "\t*dst = *src;", "\t*dst = *src;\n"
     "\tdst->thread.boundary.dynamic = NULL;\n"
     "\tdst->thread.boundary.runtime = NULL;")
edit(process, "\tptrace_hw_copy_thread(p);",
     "\tif (!args->fn)\n\t\tsb_boundary_fork(p);\n"
     "\telse\n\t\tp->thread.boundary.active = false;\n\tptrace_hw_copy_thread(p);")
edit(process, "\tfpsimd_release_task(tsk);",
     "\tsb_dynamic_drop(tsk);\n\tfpsimd_release_task(tsk);")
edit("kernel/exit.c", "\texit_mm_release(current, mm);",
     "\tsb_dynamic_release();\n\texit_mm_release(current, mm);")
edit("fs/exec.c", "\texec_mm_release(tsk, old_mm);",
     "\tsb_dynamic_release();\n\texec_mm_release(tsk, old_mm);")
# Only ordinary ramfs files from the boot archive have no earlier userspace
# write capability. Clear the mark on the first grant of write access, even
# through a hard link or a read-only open with O_TRUNC. Never deny a writer.
edit("include/linux/fs.h", "\t/* 32-bit hole */\n\tstruct rw_semaphore\ti_rwsem;",
     "\tbool\t\t\tsb_boot_file;\n\tstruct rw_semaphore\ti_rwsem;")
edit("fs/inode.c", "\tinode->i_state = 0;",
     "\tinode->i_state = 0;\n\tinode->sb_boot_file = false;")
# A mapped file stays alive through VMA splits. Linux can only merge
# file-backed mappings with identical file pointers.
edit("include/linux/fs.h", "\t/* --- cacheline 3 boundary (192 bytes) --- */",
     "\t/* --- cacheline 3 boundary (192 bytes) --- */\n\tbool\t\t\t\tsb_fetched;")
edit("fs/file_table.c", "\tf->f_mode = OPEN_FMODE(flags);",
     "\tf->f_mode = OPEN_FMODE(flags);\n\tf->sb_fetched = false;")
edit("init/initramfs.c", "#include <linux/file.h>",
     "#include <linux/file.h>\n#include <linux/ramfs.h>")
edit("init/initramfs.c", "\t\tfput(wfile);",
     "\t\tif (wfile->f_op == &ramfs_file_operations)\n"
     "\t\t\tfile_inode(wfile)->sb_boot_file = true;\n\t\tfput(wfile);")
edit("include/linux/fs.h", "static inline int get_write_access(struct inode *inode)",
     "void sb_file_write(struct inode *inode);\n"
     "static inline int get_write_access(struct inode *inode)")
edit("include/linux/fs.h", "\treturn atomic_inc_unless_negative(&inode->i_writecount) ? 0 : -ETXTBSY;",
     "\tif (!atomic_inc_unless_negative(&inode->i_writecount))\n\t\treturn -ETXTBSY;\n"
     "\tif (unlikely(READ_ONCE(inode->sb_boot_file)))\n\t\tsb_file_write(inode);\n"
     "\treturn 0;")

edit("include/linux/mm_types.h", "\t\tstruct rw_semaphore mmap_lock;",
     "\t\tunsigned long sb_generation;\n\t\tatomic64_t sb_text_generation;\n"
     "\t\tbool sb_text_changed;\n"
     "\t\tstruct rw_semaphore mmap_lock;")
lock = "include/linux/mmap_lock.h"
edit(lock, "\tmm_lock_seqcount_init(mm);",
     "\tmm->sb_generation = 1;\n\tatomic64_set(&mm->sb_text_generation, 0);\n"
     "\tmm_lock_seqcount_init(mm);")
# Notify Rust before a VMA changes, even if a later VMA fails. Detach
# covers munmap, MAP_FIXED and mremap. Forced writes keep the mapping.
edit("arch/arm64/kernel/vdso.c", "static int __init vdso_init(void)",
     """bool sb_vdso_text(const struct vm_area_struct *vma)
{
	return vma_is_special_mapping(vma, &aarch64_vdso_maps[AA64_MAP_VDSO]);
}

static int __init vdso_init(void)""")
edit("include/linux/mm.h", "static inline bool vma_is_anonymous(struct vm_area_struct *vma)",
     """bool sb_vdso_text(const struct vm_area_struct *vma);
void sb_vma_change(const struct vm_area_struct *vma, bool mapping_change);

static inline bool vma_is_anonymous(struct vm_area_struct *vma)""")
edit("mm/gup.c", "\t\t/* hugetlb does not support FOLL_FORCE|FOLL_WRITE. */",
     "\t\tsb_vma_change(vma, false);\n"
     "\t\t\t/* hugetlb does not support FOLL_FORCE|FOLL_WRITE. */")
edit("mm/mprotect.c", "\tvma = vma_modify_flags(vmi, *pprev, vma, start, end, newflags);",
     "\tsb_vma_change(vma, true);\n"
     "\tvma = vma_modify_flags(vmi, *pprev, vma, start, end, newflags);")
edit("mm/vma.c", "\tvma_start_write(next);\n\t\tmas_set(mas_detach, vms->vma_count++);",
     "\tsb_vma_change(next, true);\n"
     "\t\tvma_start_write(next);\n\t\tmas_set(mas_detach, vms->vma_count++);")
edit("kernel/rseq.c", "\tinstruction_pointer_set(regs, (unsigned long)rseq_cs.abort_ip);",
     "\tsb_dynamic_transfer();\n\tinstruction_pointer_set(regs, (unsigned long)rseq_cs.abort_ip);")
signal = "arch/arm64/kernel/signal.c"
edit(signal, "\tif (restore_sigframe(regs, frame, &ua_state))",
     "\tsb_dynamic_transfer();\n\tif (restore_sigframe(regs, frame, &ua_state))")
edit(signal, "\t\thandle_signal(&ksig, regs);",
     "\t\tsb_dynamic_transfer();\n\t\thandle_signal(&ksig, regs);")

# SVC and private BRK processing may fault or schedule. Restore the
# application frame before pending work. Otherwise the masked final
# return can do recovery and dispatch together.
entry = "arch/arm64/kernel/entry-common.c"
frame = "current->thread.boundary.dynamic, &current->thread.boundary.probe, &regs->user_regs"
# Only EL0 instruction and data aborts have a relevant fault address.
edit(entry, "\tdo_mem_abort(far, esr, regs);\n\texit_to_user_mode(regs);",
     "\tdo_mem_abort(far, esr, regs);\n\tsb_dynamic_fault(far);\n"
     "\texit_to_user_mode(regs);", count=2)
edit(entry, "\tdo_el0_svc(regs);", f"\tif (unlikely(!sb_boundary_syscall({frame})))\n"
     "\t\tsb_bad_syscall(regs->pc);\n\tdo_el0_svc(regs);")
edit(entry, "\tdo_el0_brk64(esr, regs);",
     "\tif (!sb_boundary_break(regs, esr)) {\n"
     f"\t\tsb_boundary_recover({frame});\n\t\tdo_el0_brk64(esr, regs);\n\t}}")
edit(entry, "\tflags = read_thread_flags();\n\tif (unlikely(flags & _TIF_WORK_MASK))\n"
     "\t\tdo_notify_resume(regs, flags);",
     "\tif (unlikely(current->thread.boundary.active && !current->thread.boundary.dynamic)) {\n"
     "\t\tlocal_irq_enable();\n\t\tsb_dynamic_prepare();\n\t\tlocal_irq_disable();\n\t}\n"
     "\tflags = read_thread_flags();\n"
     "\tif (unlikely(flags & _TIF_WORK_MASK)) {\n"
     f"\t\tsb_boundary_recover({frame});\n\t\tdo_notify_resume(regs, flags);\n"
     f"\t}}\n\tsb_boundary_return({frame});")
# Preserve the original PC in the synchronous fault record as well as ucontext.
edit(entry, "\tdo_fpsimd_exc(esr, regs);",
     f"\tsb_boundary_recover({frame});\n\tdo_fpsimd_exc(esr, regs);")
edit("arch/arm64/kernel/traps.c", "out_err:\n\tforce_signal_inject(SIGILL, ILL_ILLOPC, regs->pc, 0);",
     f"out_err:\n\tsb_boundary_recover({frame});\n"
     "\tforce_signal_inject(SIGILL, ILL_ILLOPC, regs->pc, 0);")
# Linux rewinds to the copy/set prologue using application instruction sizes.
edit("arch/arm64/kernel/traps.c", "\tarm64_mops_reset_regs(&regs->user_regs, esr);",
     f"\tsb_boundary_recover({frame});\n\tarm64_mops_reset_regs(&regs->user_regs, esr);")
# A successful fast clock read returns directly to the instruction after
# SVC with the same GPRs and a new exclusive epoch. The dynamic gate has
# an explicit successor there. The static proof still needs full entry.
edit("arch/arm64/kernel/seedbox_fast.c", "\tif (unlikely(!epoch))",
     "\tif (unlikely(current->thread.boundary.probe.base || !epoch))")

# Keep the bounded charge, CPU accounting and draw shared with the PV kernel.
pv = "arch/arm64/kernel/seedbox.c"
progress = "void seedbox_syscall_progress(struct pt_regs *regs, unsigned int scno)"
edit(pv, progress, "static void account_progress(unsigned int scno, bool progress, bool translator)")
edit(pv, "if (scno == SEEDBOX_PROGRESS_NR && regs->regs[0] == SEEDBOX_PROGRESS_MARK)",
     "if (progress)")
edit(pv, "if (regs->regs[7] == SEEDBOX_TRANSLATOR_MARK)", "if (translator)")
files[pv] += """
void seedbox_syscall_progress(struct pt_regs *regs, unsigned int scno)
{
\tbool native = !current->thread.boundary.probe.base && !current->thread.boundary.active;

\taccount_progress(scno,
\t\tnative && scno == SEEDBOX_PROGRESS_NR && regs->regs[0] == SEEDBOX_PROGRESS_MARK,
\t\tnative && regs->regs[7] == SEEDBOX_TRANSLATOR_MARK);
}

void sb_boundary_charge(void)
{
\taccount_progress(SEEDBOX_PROGRESS_NR, true, false);
}
"""
for path, content in files.items():
    (root / path).write_text(content)
