"""Tasks waiting on futexes, grouped by futex: the address, the waiters and
whether the futex is process-private or shared.

    drgn -c CORE -s VMLINUX futex.py
"""
from drgn import container_of
from drgn.helpers.linux.list import list_for_each_entry

FUT_OFF_INODE, FUT_OFF_MMSHARED = 1, 2

data = prog["__futex_data"]
waiters = {}
for index in range(data.hashsize.value_()):
    bucket = data.queues[index]
    if not bucket.waiters.counter.value_():
        continue
    for q in list_for_each_entry("struct futex_q", bucket.chain.node_list.address_of_(), "list.node_list"):
        key = q.key
        offset = key.both.offset.value_()
        if offset & FUT_OFF_INODE:
            where = f"shared inode seq {key.shared.i_seq.value_()} page {key.shared.pgoff.value_()} +{offset & ~3:#x}"
        else:
            kind = "shared-mm" if offset & FUT_OFF_MMSHARED else "private"
            where = f"{kind} mm {key.private.mm.value_():#x} uaddr {key.private.address.value_() + (offset & ~3):#x}"
        task = q.task
        waiters.setdefault(where, []).append(
            f"{task.pid.value_()}({task.comm.string_().decode(errors='replace')})")
for where, tasks in sorted(waiters.items()):
    print(f"{where}: {len(tasks)} waiting: {' '.join(tasks)}")
print(f"{sum(len(t) for t in waiters.values())} futex waiters on {len(waiters)} futexes")
