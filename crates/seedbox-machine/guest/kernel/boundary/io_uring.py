"""io_uring waits shared by the two PV guests."""


def io_uring_waits(edit):
    # Linux ends these loops with a tick or on another processor. This guest
    # has one processor, and its clock does not move while the kernel loops.
    sqpoll = "io_uring/sqpoll.c"
    # The polling thread looks for new submissions for sq_thread_idle after the
    # last one. Nobody can submit while it does, so sleep at once. That sets
    # IORING_SQ_NEED_WAKEUP, which every application has to check anyway.
    edit(sqpoll, "\t\tif (sqt_spin || !time_after(jiffies, timeout)) {\n",
         "\t\t/* Seedbox: no application can submit while this thread polls. */\n"
         "\t\tif (sqt_spin) {\n")
    # It does not sleep on a ring with submissions. It never takes those of a
    # closed ring, or of a disabled one until enabling it wakes this thread.
    edit(sqpoll, "\t\t\t\tif (io_sqring_entries(ctx)) {\n",
         "\t\t\t\tif (io_sqring_entries(ctx) &&\n"
         "\t\t\t\t    !percpu_ref_is_dying(&ctx->refs) &&\n"
         "\t\t\t\t    !(ctx->flags & IORING_SETUP_R_DISABLED)) {\n")
    # Asked to park, it drops and retakes its lock until the other task has had
    # it. Sleep until then, as Linux does from 6.15.
    edit(sqpoll, "\t\t\tdid_sig = get_signal(&ksig);\n\t\tcond_resched();\n",
         "\t\t\tdid_sig = get_signal(&ksig);\n"
         "\t\twait_event(sqd->wait, !atomic_read(&sqd->park_pending));\n")
    edit(sqpoll, "\t\tset_bit(IO_SQ_THREAD_SHOULD_PARK, &sqd->state);\n"
         "\tmutex_unlock(&sqd->lock);\n",
         "\t\tset_bit(IO_SQ_THREAD_SHOULD_PARK, &sqd->state);\n"
         "\tmutex_unlock(&sqd->lock);\n\twake_up(&sqd->wait);\n")
    # Closing a ring, and the polling thread's exit, cancel requests until none
    # is left to cancel, and count one that a worker is running. That worker has
    # been told and needs the processor. Not counting it, both go on to sleep.
    edit("io_uring/io_uring.c", "\t\tret |= (cret != IO_WQ_CANCEL_NOTFOUND);\n",
         "\t\tret |= (cret == IO_WQ_CANCEL_OK);\t/* Seedbox: not RUNNING. */\n", 2)
    # The polling thread cancels its own requests when its process exits, but
    # running task work leaves it runnable, so its sleep there returned at once.
    edit("io_uring/io_uring.c",
         "\t\tio_run_task_work();\n\t\tio_uring_drop_tctx_refs(current);\n",
         "\t\tio_run_task_work();\n"
         "\t\tset_current_state(TASK_INTERRUPTIBLE);\t/* Seedbox: still wait. */\n"
         "\t\tio_uring_drop_tctx_refs(current);\n")
