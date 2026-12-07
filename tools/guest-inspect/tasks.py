"""Every task in the guest: pid, thread group, state, command, user pc/sp and
where it waits in the kernel.

    drgn -c CORE -s VMLINUX tasks.py [--stacks]
"""
import sys

from drgn import Object
from drgn.helpers.linux.pid import for_each_task
from drgn.helpers.linux.cpumask import for_each_online_cpu
from drgn.helpers.linux.sched import cpu_curr, task_state_to_char

STACKS = "--stacks" in sys.argv[1:]
# Scheduler frames say only that a task sleeps; skip them for the wait site.
SCHEDULER = ("__switch_to", "context_switch", "__schedule", "__schedule_loop", "schedule",
             "schedule_preempt_disabled",
             "schedule_timeout", "schedule_hrtimeout_range", "schedule_hrtimeout_range_clock",
             "do_nanosleep", "hrtimer_nanosleep")


def user_registers(task):
    """The user registers saved at the top of a user task's kernel stack."""
    if not task.mm:
        return None
    # The linker script reserves THREAD_SIZE for the initial task's stack.
    size = prog.symbol("__end_init_stack").address - prog.symbol("__start_init_stack").address
    regs_type = prog.type("struct pt_regs")
    address = task.stack.value_() + size - regs_type.size
    return Object(prog, regs_type, address=address)


def frames(task):
    try:
        trace = prog.stack_trace(task)
    except Exception as error:  # a task between contexts has no unwindable stack
        return [f"<{error}>"]
    return [frame.name or hex(frame.pc) for frame in trace]


def main():
    on_cpu = {}
    for cpu in for_each_online_cpu(prog):
        task = cpu_curr(prog, cpu)
        on_cpu[task.value_()] = cpu
        where = frames(task)
        print(f"CPU {cpu}: pid {task.pid.value_()} ({task.comm.string_().decode(errors='replace')}) "
              f"at {where[0] if where else '?'}")
    print(f"{'PID':>6} {'TGID':>6} {'ST':2} {'CPU':>3} {'COMM':16} {'USER PC':>18} {'USER SP':>18}  WAIT")
    count = 0
    for task in sorted(for_each_task(prog), key=lambda t: t.pid.value_()):
        count += 1
        regs = user_registers(task)
        pc = f"{regs.pc.value_():#18x}" if regs is not None else f"{'-':>18}"
        sp = f"{regs.sp.value_():#18x}" if regs is not None else f"{'-':>18}"
        stack = frames(task)
        wait = next((name for name in stack if name not in SCHEDULER), "")
        cpu = on_cpu.get(task.value_(), "")
        comm = task.comm.string_().decode(errors="replace")
        print(f"{task.pid.value_():6} {task.tgid.value_():6} {task_state_to_char(task):2} {cpu!s:>3} "
              f"{comm:16} {pc} {sp}  {wait}")
        if STACKS:
            for name in stack:
                print(f"{'':12}{name}")
    print(f"{count} tasks")


main()
