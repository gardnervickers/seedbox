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

/* Only this single-CPU kernel grants the boot-file proof. A new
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

#define SB_HVC_COV_MODULE 0x86005b02ULL

static u64 sb_cov_fnv1a(u8 exec_file, const u8 *name, size_t len)
{
	u64 h = 0xcbf29ce484222325ULL ^ (u64)exec_file;
	size_t i;

	for (i = 0; i < len; i++) {
		h ^= (u64)name[i];
		h *= 0x100000001b3ULL;
	}
	/* Reserve 0 (none), 1 (vdso), 2 (anonymous). */
	return h <= 2 ? (h | (1ULL << 63)) : h;
}

static void sb_hvc_cov_module(u64 module_hash, u64 flags, const char *name, size_t len)
{
#ifdef CONFIG_ARM64
	u64 w[5] = {};
	size_t n = min_t(size_t, len, sizeof(w));

	memcpy(w, name, n);
	{
		register u64 x0 asm("x0") = SB_HVC_COV_MODULE;
		register u64 x1 asm("x1") = module_hash;
		register u64 x2 asm("x2") = flags | ((u64)n << 8);
		register u64 x3 asm("x3") = w[0];
		register u64 x4 asm("x4") = w[1];
		register u64 x5 asm("x5") = w[2];
		register u64 x6 asm("x6") = w[3];
		register u64 x7 asm("x7") = w[4];

		asm volatile("hvc #0"
			     :
			     : "r"(x0), "r"(x1), "r"(x2), "r"(x3),
			       "r"(x4), "r"(x5), "r"(x6), "r"(x7)
			     : "memory");
	}
#else
	(void)module_hash;
	(void)flags;
	(void)name;
	(void)len;
#endif
}

/* Only Linux interprets VMAs and file ownership. The policy checks the
 * supplied facts before any force-read, including execute-only pages. */
struct sb_mapping sb_linux_mapping_info(u64 pc, u64 *start, u64 *end,
					u64 *file_base, u64 *module_hash)
{
	struct mm_struct *mm = current->mm;
	struct sb_mapping m = {};
	struct vm_area_struct *vma;
	struct file *file;
	char name[40];
	size_t namelen = 0;
	u64 fbase = 0;
	u64 mhash = 0;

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
		if (module_hash) {
			const struct qstr *qn = &file->f_path.dentry->d_name;

			fbase = (u64)vma->vm_pgoff << PAGE_SHIFT;
			namelen = min_t(size_t, qn->len, sizeof(name));
			memcpy(name, qn->name, namelen);
			mhash = sb_cov_fnv1a(m.exec_file, (const u8 *)name, namelen);
		}
	} else if (module_hash) {
		mhash = m.vdso ? 1ULL : 2ULL;
	}
out:
	mmap_read_unlock(mm);
	if (file_base)
		*file_base = fbase;
	if (module_hash) {
		*module_hash = mhash;
		if (namelen > 0) {
			u64 flags = (u64)m.exec_file | ((u64)m.vdso << 1) | ((u64)m.boot_file << 2);

			sb_hvc_cov_module(mhash, flags, name, namelen);
		}
	}
	return m;
}

struct sb_mapping sb_linux_mapping_range(u64 pc, u64 *start, u64 *end)
{
	return sb_linux_mapping_info(pc, start, end, NULL, NULL);
}

u64 sb_text_generation(void)
{
	return atomic64_read(&current->mm->sb_text_generation) +
	       atomic64_read(&sb_file_changes);
}
