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
}
