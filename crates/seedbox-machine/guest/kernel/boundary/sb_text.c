// SPDX-License-Identifier: GPL-2.0
/* Linux supplies VMA and inode facts. Rust decides which executable
 * mappings can retain direct links and when they must be revoked. */
#include <linux/file.h>
#include <linux/mm.h>
#include <linux/sched.h>
#include "sb_text.h"

static_assert(sizeof(struct sb_mapping) == 40);
static_assert(offsetof(struct sb_mapping, generation) == 0);
static_assert(offsetof(struct sb_mapping, start_code) == 8);
static_assert(offsetof(struct sb_mapping, end_code) == 16);
static_assert(offsetof(struct sb_mapping, present) == 24);
static_assert(offsetof(struct sb_mapping, executable) == 25);
static_assert(offsetof(struct sb_mapping, readable) == 26);
static_assert(offsetof(struct sb_mapping, writable) == 27);
static_assert(offsetof(struct sb_mapping, shared) == 28);
static_assert(offsetof(struct sb_mapping, special) == 29);
static_assert(offsetof(struct sb_mapping, revoked) == 30);
static_assert(offsetof(struct sb_mapping, vdso) == 31);
static_assert(offsetof(struct sb_mapping, exec_file) == 32);
static_assert(offsetof(struct sb_mapping, denied_writes) == 33);
static_assert(offsetof(struct sb_mapping, hsm) == 34);
static_assert(offsetof(struct sb_mapping, boot_file) == 35);
static_assert(offsetof(struct sb_mapping, writer) == 36);
static_assert(offsetof(struct sb_mapping, writable_alias) == 37);
static_assert(offsetof(struct sb_mapping, private_copy) == 38);
static_assert(offsetof(struct sb_mapping, fetched) == 39);
static_assert(sizeof(struct sb_invalidation) == 3);
static_assert(offsetof(struct sb_invalidation, revoke_text) == 0);
static_assert(offsetof(struct sb_invalidation, advance_generation) == 1);
static_assert(offsetof(struct sb_invalidation, revoke_library) == 2);
extern struct sb_invalidation sb_invalidate(struct sb_mapping, u64, u64, bool);

/* Only this opt-in, single-CPU kernel grants the boot-file proof. A new
 * writer may belong to a different mm or have no current user mm at all.
 * Revoke before the writer gets access, even if it never changes the file. */
static atomic64_t sb_file_changes = ATOMIC64_INIT(0);

void sb_file_write(struct inode *inode)
{
	WRITE_ONCE(inode->sb_boot_file, false);
	atomic64_inc(&sb_file_changes);
}

static struct sb_mapping text_info(const struct vm_area_struct *vma)
{
	return (struct sb_mapping) {
		.start_code = vma->vm_mm->start_code,
		.end_code = vma->vm_mm->end_code,
		.executable = !!(vma->vm_flags & VM_EXEC),
		.vdso = sb_vdso_text(vma),
		.boot_file = vma->vm_file && READ_ONCE(file_inode(vma->vm_file)->sb_boot_file),
		.fetched = vma->vm_file && READ_ONCE(vma->vm_file->sb_fetched),
	};
}

/* Only mapping changes hold mmap_write_lock. A forced write can
 * revoke the text proof under a read lock, so that flag is one-way. */
void sb_vma_change(const struct vm_area_struct *vma, bool mapping_change)
{
	struct mm_struct *mm = vma->vm_mm;
	struct sb_invalidation change = sb_invalidate(text_info(vma), vma->vm_start,
						   vma->vm_end, mapping_change);

	if (change.revoke_text)
		WRITE_ONCE(mm->sb_text_changed, true);
	if (change.revoke_text || change.revoke_library)
		atomic64_inc(&mm->sb_text_generation);
	if (change.advance_generation)
		mm->sb_generation++;
}

/* Only Linux interprets VMAs and file ownership. The policy checks the
 * supplied facts before any force-read, including execute-only pages. */
struct sb_mapping sb_linux_mapping_range(u64 pc, u64 *start, u64 *end)
{
	struct mm_struct *mm = current->mm;
	struct sb_mapping m = {};
	struct vm_area_struct *vma;
	struct file *file;

	mmap_read_lock(mm);
	vma = vma_lookup(mm, pc);
	if (!vma)
		goto out;
	if (start)
		*start = vma->vm_start;
	if (end)
		*end = vma->vm_end;
	m = text_info(vma);
	m.present = 1;
	m.generation = mm->sb_generation;
	m.readable = !!(vma->vm_flags & VM_READ);
	m.writable = !!(vma->vm_flags & VM_WRITE);
	m.shared = !!(vma->vm_flags & (VM_SHARED | VM_MAYSHARE));
	m.special = !!(vma->vm_flags & (VM_IO | VM_PFNMAP));
	m.revoked = READ_ONCE(mm->sb_text_changed);
	file = vma->vm_file;
	if (file) {
		int writers = atomic_read(&file_inode(file)->i_writecount);

		/* Publish under mmap_lock before even the first code read. */
		if (m.boot_file && !m.fetched)
			WRITE_ONCE(file->sb_fetched, true);
		m.exec_file = file == rcu_access_pointer(mm->exe_file);
		m.denied_writes = writers < 0;
		m.writer = writers > 0;
		m.writable_alias = mapping_writably_mapped(file->f_mapping);
		m.private_copy = vma->anon_vma != NULL;
		m.hsm = !!FMODE_FSNOTIFY_HSM(file->f_mode);
	}
out:
	mmap_read_unlock(mm);
	return m;
}

u64 sb_text_generation(void)
{
	return atomic64_read(&current->mm->sb_text_generation) +
	       atomic64_read(&sb_file_changes);
}
