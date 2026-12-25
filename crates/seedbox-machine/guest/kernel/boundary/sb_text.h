/* SPDX-License-Identifier: GPL-2.0 */
#ifndef SB_TEXT_H
#define SB_TEXT_H
#include <linux/types.h>

struct sb_mapping {
	u64 generation, start_code, end_code;
	u8 present, executable, readable, writable, shared, special;
	u8 revoked, vdso, exec_file, denied_writes, hsm;
	u8 boot_file, writer, writable_alias, private_copy, fetched;
};

struct sb_invalidation {
	bool revoke_text, advance_generation, revoke_library;
};

struct sb_mapping sb_linux_mapping_range(u64, u64 *, u64 *);
struct sb_mapping sb_linux_mapping_info(u64, u64 *, u64 *, u64 *, u64 *);
void sb_linux_observe_block(u64, u64, u32, u32);
u64 sb_text_generation(void);
#endif
