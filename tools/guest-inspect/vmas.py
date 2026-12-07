"""Memory mappings of user tasks, like /proc/PID/maps.

    drgn -c CORE -s VMLINUX vmas.py [PID...]
"""
import sys

from drgn.helpers.linux.fs import d_path
from drgn.helpers.linux.mm import for_each_vma
from drgn.helpers.linux.pid import find_task, for_each_task

# /proc/PID/maps shows "s" for VM_MAYSHARE: a read-only MAP_SHARED file
# mapping has VM_SHARED cleared.
VM_READ, VM_WRITE, VM_EXEC, VM_MAYSHARE = 0x1, 0x2, 0x4, 0x80


def name(vma, mm):
    if vma.vm_file:
        return d_path(vma.vm_file.f_path).decode(errors="replace")
    start, end = vma.vm_start.value_(), vma.vm_end.value_()
    if start < mm.brk.value_() and end > mm.start_brk.value_():
        return "[heap]"
    if start <= mm.start_stack.value_() < end:
        return "[stack]"
    return ""


def show(task):
    mm = task.mm
    comm = task.comm.string_().decode(errors="replace")
    print(f"== pid {task.pid.value_()} ({comm})")
    for vma in for_each_vma(mm):
        flags = vma.vm_flags.value_()
        perms = "".join(c if flags & bit else "-" for c, bit in
                        (("r", VM_READ), ("w", VM_WRITE), ("x", VM_EXEC))) + ("s" if flags & VM_MAYSHARE else "p")
        offset = vma.vm_pgoff.value_() << 12
        print(f"{vma.vm_start.value_():012x}-{vma.vm_end.value_():012x} {perms} {offset:08x}  {name(vma, mm)}")


pids = [int(arg) for arg in sys.argv[1:]]
tasks = [find_task(prog, pid) for pid in pids] if pids else [
    t for t in for_each_task(prog) if t.mm and t.pid == t.tgid]
for task in tasks:
    show(task)
