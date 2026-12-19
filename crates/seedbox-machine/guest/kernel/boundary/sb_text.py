"""Executable-source lifetime hooks shared by the two PV guests."""


def text_hooks(edit):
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
         "\t\tbool sb_text_changed;\n\t\tstruct sb_mm_cache *sb_cache;\n"
         "\t\tstruct rw_semaphore mmap_lock;")
    lock = "include/linux/mmap_lock.h"
    edit(lock, "\tmm_lock_seqcount_init(mm);",
         "\tmm->sb_generation = 1;\n\tatomic64_set(&mm->sb_text_generation, 0);\n"
         "\tmm->sb_cache = NULL;\n"
         "\tmm_lock_seqcount_init(mm);")
    # Notify Rust before a VMA changes, even if a later VMA fails. Detach
    # covers munmap, MAP_FIXED and mremap. Forced writes keep the mapping.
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
