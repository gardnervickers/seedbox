"""Directory-cache waits shared by the two PV guests."""


def dcache_waits(edit):
    # shrink_dcache_parent() waits for dentries another task is still freeing
    # by walking the tree again and again. It expects a tick to schedule that
    # task, but the PV clock moves only on charges and the walk makes none: on
    # the one CPU it never ends. Sleep until the other task has let go of a
    # dentry, which is what the walk was waiting to see.
    dcache = "fs/dcache.c"
    edit(dcache, "static void d_shrink_del(struct dentry *dentry)\n{\n",
         """/* Seedbox: shrink_dcache_parent() sleeps here while other tasks hold dentries
 * it must see gone, either dying or on a shrink list of theirs. */
static DECLARE_WAIT_QUEUE_HEAD(seedbox_dentry_wait);

static void seedbox_dentry_released(void)
{
	if (wq_has_sleeper(&seedbox_dentry_wait))
		wake_up_all(&seedbox_dentry_wait);
}

static void d_shrink_del(struct dentry *dentry)
{
""")
    edit(dcache, "\tdentry->d_flags &= ~(DCACHE_SHRINK_LIST | DCACHE_LRU_LIST);\n",
         "\tdentry->d_flags &= ~(DCACHE_SHRINK_LIST | DCACHE_LRU_LIST);\n"
         "\tseedbox_dentry_released();\n")
    edit(dcache, "\tdentry_unlist(dentry);\n",
         "\tdentry_unlist(dentry);\n\tseedbox_dentry_released();\n")
    edit(dcache, "\t\tstruct dentry *victim;\n\t};\n\tstruct list_head dispose;\n",
         "\t\tstruct dentry *victim;\n\t};\n\tbool held;\t/* Another task holds one. */\n"
         "\tstruct list_head dispose;\n")
    edit(dcache, "\t\t\treturn D_WALK_QUIT;\n\t\t}\n\t\tto_shrink_list(dentry, &data->dispose);\n\t}\n",
         "\t\t\treturn D_WALK_QUIT;\n\t\t}\n\t\tto_shrink_list(dentry, &data->dispose);\n"
         "\t} else if (dentry->d_lockref.count < 0 ||\n"
         "\t\t   (dentry->d_flags & DCACHE_SHRINK_LIST)) {\n"
         "\t\tdata->held = true;\n\t}\n")
    # Queue before the walk, so no release after it is missed.
    edit(dcache, "\t\tdata.victim = NULL;\n\t\td_walk(parent, &data, select_collect2);\n",
         "\t\tdata.victim = NULL;\n"
         "\t\tDEFINE_WAIT(wait);\n"
         "\t\tprepare_to_wait(&seedbox_dentry_wait, &wait, TASK_UNINTERRUPTIBLE);\n"
         "\t\td_walk(parent, &data, select_collect2);\n"
         "\t\tif (data.held && !data.victim && list_empty(&data.dispose))\n"
         "\t\t\tschedule();\n"
         "\t\tfinish_wait(&seedbox_dentry_wait, &wait);\n")
