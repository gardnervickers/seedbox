// SPDX-License-Identifier: GPL-2.0
/* Linux supplies VMA and inode facts. Rust decides which executable
 * mappings can retain direct links and when they must be revoked. */
#include <linux/file.h>
#include <linux/mm.h>
#include <linux/sched.h>
#include "sb_text.h"
#ifdef CONFIG_ARM64
#include <linux/arm-smccc.h>
#endif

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

#ifdef CONFIG_ARM64
/* Which application code runs, for a host that records it: pv/coverage.rs
 * answers these. Any hypercall may change x0 to x3, whether or not a host
 * knows it, so use Linux's wrapper, which tells the compiler. */
#define SB_COVERAGE_QUERY 0x86005b00U
#define SB_COVERAGE_BLOCK 0x86005b01U
#define SB_COVERAGE_MODULE 0x86005b02U

/* Ask once per boot, so that one nobody records costs one exit in all. */
static bool sb_recording(void)
{
	static s8 recording;

	if (!recording) {
		struct arm_smccc_res res;

		arm_smccc_1_1_hvc(SB_COVERAGE_QUERY, &res);
		recording = res.a0 == 1 ? 1 : -1;
	}
	return recording > 0;
}

void sb_linux_observe_block(u64 module, u64 file_offset, u32 flags, u32 count)
{
	struct arm_smccc_res res;

	if (sb_recording())
		arm_smccc_1_1_hvc(SB_COVERAGE_BLOCK, module, file_offset,
				  (u64)count << 32 | flags, &res);
}

static u64 sb_fnv1a(u64 hash, const void *bytes, size_t len)
{
	const u8 *byte = bytes;

	while (len--)
		hash = (hash ^ *byte++) * 0x100000001b3ULL;
	return hash;
}

/* Name the file and return its hash, which has to be the same on every
 * machine and in every run. An inode number is not, and a name alone is
 * shared by every program called "server", so add the size. */
static u64 sb_report_module(struct file *file, u64 flags)
{
	const struct qstr *name = &file->f_path.dentry->d_name;
	size_t len = min_t(size_t, name->len, 40);
	loff_t size = i_size_read(file_inode(file));
	struct arm_smccc_res res;
	u64 hash = 0xcbf29ce484222325ULL ^ (flags & 1);
	u64 w[5] = {};

	memcpy(w, name->name, len);
	hash = sb_fnv1a(hash, w, len);
	hash = sb_fnv1a(hash, &size, sizeof(size));
	/* 1 is the vDSO and 2 is memory with no file. */
	hash = hash > 2 ? hash : ~hash;
	arm_smccc_1_1_hvc(SB_COVERAGE_MODULE, hash, (u64)len << 8 | flags,
			  w[0], w[1], w[2], w[3], w[4], &res);
	return hash;
}
#else
static bool sb_recording(void) { return false; }
static u64 sb_report_module(struct file *file, u64 flags) { return 0; }
#endif

/* Only Linux interprets VMAs and file ownership. The policy checks the
 * supplied facts before any force-read, including execute-only pages. For a
 * host that records coverage, also say which file this maps and from where;
 * otherwise those two are left alone. */
struct sb_mapping sb_linux_mapping_info(u64 pc, u64 *start, u64 *end,
					u64 *file_base, u64 *module_hash)
{
	struct mm_struct *mm = current->mm;
	struct sb_mapping m = {};
	struct vm_area_struct *vma;
	struct file *file;
	bool record = module_hash && sb_recording();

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
		if (record) {
			*file_base = (u64)vma->vm_pgoff << PAGE_SHIFT;
			*module_hash = sb_report_module(file, m.exec_file | m.vdso << 1 |
							m.boot_file << 2);
		}
	} else if (record) {
		*module_hash = m.vdso ? 1 : 2;
	}
out:
	mmap_read_unlock(mm);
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
