// SPDX-License-Identifier: GPL-2.0
//! Proof for executable mappings shared by both PV translators.

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Mapping {
    pub generation: u64,
    pub start_code: u64,
    pub end_code: u64,
    pub present: u8,
    pub executable: u8,
    pub readable: u8,
    pub writable: u8,
    pub shared: u8,
    pub special: u8,
    pub revoked: u8,
    pub vdso: u8,
    pub exec_file: u8,
    pub denied_writes: u8,
    pub hsm: u8,
    pub boot_file: u8,
    pub writer: u8,
    pub writable_alias: u8,
    pub private_copy: u8,
    pub fetched: u8,
}

const _: () = {
    assert!(core::mem::size_of::<Mapping>() == 40);
    assert!(core::mem::offset_of!(Mapping, generation) == 0);
    assert!(core::mem::offset_of!(Mapping, start_code) == 8);
    assert!(core::mem::offset_of!(Mapping, end_code) == 16);
    assert!(core::mem::offset_of!(Mapping, present) == 24);
    assert!(core::mem::offset_of!(Mapping, executable) == 25);
    assert!(core::mem::offset_of!(Mapping, readable) == 26);
    assert!(core::mem::offset_of!(Mapping, writable) == 27);
    assert!(core::mem::offset_of!(Mapping, shared) == 28);
    assert!(core::mem::offset_of!(Mapping, special) == 29);
    assert!(core::mem::offset_of!(Mapping, revoked) == 30);
    assert!(core::mem::offset_of!(Mapping, vdso) == 31);
    assert!(core::mem::offset_of!(Mapping, exec_file) == 32);
    assert!(core::mem::offset_of!(Mapping, denied_writes) == 33);
    assert!(core::mem::offset_of!(Mapping, hsm) == 34);
    assert!(core::mem::offset_of!(Mapping, boot_file) == 35);
    assert!(core::mem::offset_of!(Mapping, writer) == 36);
    assert!(core::mem::offset_of!(Mapping, writable_alias) == 37);
    assert!(core::mem::offset_of!(Mapping, private_copy) == 38);
    assert!(core::mem::offset_of!(Mapping, fetched) == 39);
    assert!(core::mem::size_of::<Invalidation>() == 3);
    assert!(core::mem::offset_of!(Invalidation, revoke_text) == 0);
    assert!(core::mem::offset_of!(Invalidation, advance_generation) == 1);
    assert!(core::mem::offset_of!(Invalidation, revoke_library) == 2);
};

/// Executable mappings are checked by generation and source bytes.
/// Changes to the initial program text or vDSO disable fixed links in
/// this address space. Changes to other executable boot mappings discard
/// existing links. A fresh lookup can prove a surviving mapping again.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalidation {
    pub revoke_text: bool,
    pub advance_generation: bool,
    pub revoke_library: bool,
}

impl Mapping {
    pub fn invalidate(self, area: core::ops::Range<u64>, mapping_change: bool) -> Invalidation {
        Invalidation {
            revoke_text: self.vdso != 0
                || (area.start < self.end_code && area.end > self.start_code),
            // The loader can replace parts of a file mapping before any
            // code was fetched from it. There are no links to retire yet.
            revoke_library: self.executable != 0 && self.boot_file != 0 && self.fetched != 0,
            // Forced writes leave the mapping intact. Mutable code still
            // has to match the source bytes.
            advance_generation: mapping_change && self.executable != 0,
        }
    }
}

impl Mapping {
    pub fn stable(self, pc: u64, size: u64) -> bool {
        let initial_text = self.exec_file != 0
            && self.denied_writes != 0
            && self.hsm == 0
            && pc >= self.start_code
            && pc.checked_add(size).is_some_and(|end| end <= self.end_code);
        // The boot mark is permanent until the first writer. A
        // previously writable private page can be discarded without a
        // mapping change, so keep checking it even after write protection.
        let library = self.boot_file != 0
            && self.exec_file == 0
            && self.writer == 0
            && self.writable_alias == 0
            && self.private_copy == 0
            && self.hsm == 0;
        self.readable != 0
            && self.writable == 0
            && self.shared == 0
            && self.revoked == 0
            && (self.vdso != 0 || initial_text || library)
    }

    /// Whether this mapping's facts remain valid across its entire VMA
    /// while `mm->sb_generation` and `sb_text_generation` are unchanged.
    pub fn cacheable(self) -> bool {
        if self.present == 0 || self.executable == 0 || self.readable == 0 || self.special != 0 {
            return false;
        }
        // Mutable or non-boot mappings never qualify for fixed links (`stable`
        // is unconditionally false across the whole VMA). Presence and R/W/X
        // flags cannot change without bumping `mm->sb_generation`.
        if self.writable != 0 || (self.boot_file == 0 && self.exec_file == 0 && self.vdso == 0) {
            return true;
        }
        let initial_text = self.exec_file != 0 && self.denied_writes != 0 && self.hsm == 0;
        let library = self.boot_file != 0
            && self.exec_file == 0
            && self.writer == 0
            && self.writable_alias == 0
            && self.private_copy == 0
            && self.hsm == 0;
        self.shared == 0 && self.revoked == 0 && (self.vdso != 0 || initial_text || library)
    }
}

/// Observational file-mapping metadata cached beside a VMA so compiled blocks
/// can be attributed to ASLR-independent `(module_hash, file_offset)` pairs
/// without taking `mmap_lock` again.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmaMeta {
    pub file_base: u64,
    pub module_hash: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct VmaEntry {
    start: u64,
    end: u64,
    text_generation: u64,
    mapping: Mapping,
    meta: VmaMeta,
}

/// Small per-address-space cache of executable VMAs. Valid in zeroed storage.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VmaCache {
    next: u32,
    _pad: u32,
    entries: [VmaEntry; 8],
}

impl VmaCache {
    pub fn lookup(&self, pc: u64, generation: u64, text_generation: u64) -> Option<Mapping> {
        self.lookup_with_meta(pc, generation, text_generation)
            .map(|(m, _, _)| m)
    }

    pub fn lookup_with_meta(
        &self,
        pc: u64,
        generation: u64,
        text_generation: u64,
    ) -> Option<(Mapping, u64, VmaMeta)> {
        for entry in &self.entries {
            if pc >= entry.start
                && pc < entry.end
                && entry.mapping.generation == generation
                && entry.text_generation == text_generation
            {
                return Some((entry.mapping, entry.start, entry.meta));
            }
        }
        None
    }

    pub fn insert(&mut self, start: u64, end: u64, text_generation: u64, mapping: Mapping) {
        self.insert_with_meta(start, end, text_generation, mapping, VmaMeta::default());
    }

    pub fn insert_with_meta(
        &mut self,
        start: u64,
        end: u64,
        text_generation: u64,
        mapping: Mapping,
        meta: VmaMeta,
    ) {
        if start < end && mapping.cacheable() {
            let slot = (self.next as usize) & (self.entries.len() - 1);
            self.next = self.next.wrapping_add(1);
            self.entries[slot] = VmaEntry {
                start,
                end,
                text_generation,
                mapping,
                meta,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stable_exec(generation: u64) -> Mapping {
        Mapping {
            generation,
            start_code: 0x1000,
            end_code: 0x5000,
            present: 1,
            executable: 1,
            readable: 1,
            exec_file: 1,
            denied_writes: 1,
            ..Mapping::default()
        }
    }

    #[test]
    fn vma_cache_only_retains_cacheable_mappings_and_respects_generations() {
        let mut cache = VmaCache::default();
        let m = stable_exec(7);
        // Execute-only, non-executable, and special mappings are never stored.
        cache.insert(0x1000, 0x5000, 3, Mapping { readable: 0, ..m });
        assert!(cache.lookup(0x2000, 7, 3).is_none());
        cache.insert(0x1000, 0x5000, 3, Mapping { special: 1, ..m });
        assert!(cache.lookup(0x2000, 7, 3).is_none());
        // A read-only boot library with an active writer is not cached.
        cache.insert(
            0x1000,
            0x5000,
            3,
            Mapping {
                exec_file: 0,
                boot_file: 1,
                writer: 1,
                ..m
            },
        );
        assert!(cache.lookup(0x2000, 7, 3).is_none());

        // Writable JIT and non-boot RO+EXEC mappings are cached until generation changes.
        let rwx = Mapping { writable: 1, ..m };
        cache.insert(0x6000, 0x9000, 3, rwx);
        assert!(cache.lookup(0x7000, 7, 3).is_some());
        assert!(cache.lookup(0x7000, 8, 3).is_none());
        let non_boot = Mapping {
            exec_file: 0,
            boot_file: 0,
            ..m
        };
        cache.insert(0xa000, 0xd000, 3, non_boot);
        assert!(cache.lookup(0xb000, 7, 3).is_some());
        assert!(!cache.lookup(0xb000, 7, 3).unwrap().stable(0xb000, 4));

        cache.insert(0x1000, 0x5000, 3, m);
        assert!(cache.lookup(0x1000, 7, 3).is_some());
        assert!(cache.lookup(0x4ffc, 7, 3).is_some());
        assert!(cache.lookup(0x5000, 7, 3).is_none());
        assert!(cache.lookup(0x2000, 8, 3).is_none());
        assert!(cache.lookup(0x2000, 7, 4).is_none());

        // Round-robin eviction over 8 slots replaces the oldest entry.
        for i in 1..=8u64 {
            let base = 0x1_0000 * i;
            cache.insert(base, base + 0x1000, 3, m);
        }
        assert!(cache.lookup(0x2000, 7, 3).is_none());
        for i in 1..=8u64 {
            assert!(cache.lookup(0x1_0000 * i + 4, 7, 3).is_some());
        }
    }

    #[test]
    fn vma_cache_preserves_file_offset_metadata_across_hits() {
        let mut cache = VmaCache::default();
        let m = stable_exec(11);
        let meta = VmaMeta {
            file_base: 0x2000,
            module_hash: 0xdead_beef_cafe_babe,
        };
        cache.insert_with_meta(0x5555_0000, 0x5555_4000, 5, m, meta);
        let (got_m, start, got_meta) = cache
            .lookup_with_meta(0x5555_1234, 11, 5)
            .expect("cached mapping");
        assert_eq!(got_m.generation, 11);
        assert_eq!(start, 0x5555_0000);
        assert_eq!(got_meta, meta);
        let file_offset = 0x5555_1234u64
            .wrapping_sub(start)
            .wrapping_add(got_meta.file_base);
        assert_eq!(file_offset, 0x3234);
    }
}
