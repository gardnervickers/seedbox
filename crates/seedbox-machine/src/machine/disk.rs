//! Private in-memory sector store: an immutable owned base under a durable
//! overlay and an unflushed (volatile) overlay, in 512-byte sectors.
//!
//! All operations complete synchronously and touch no host storage. A
//! completed write is unflushed; reads see it at once. [`Store::flush`] makes
//! every earlier completed write durable. [`Store::discard_unflushed`] drops
//! every unflushed write and keeps durable data; when a machine applies it is
//! not decided here. [`Clone`] is an owned capture: it preserves both layers
//! separately, never flushes, and stays independent of later source changes.
//! A zero sector is ordinary data, never a hole that exposes older layers.
//! Failed operations change nothing.

use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

// Explicit canonical paths also support the standalone QEMU Rust FFI build.
// The PV worker imports this store through its common library dependency.
#[cfg_attr(seedbox_disk_abi, path = "disk/codec.rs")]
pub mod codec;
// Only the QEMU static library (`--cfg seedbox_disk_abi`) exports this ABI.
#[cfg(any(test, seedbox_disk_abi))]
#[cfg_attr(seedbox_disk_abi, path = "disk/abi.rs")]
mod abi;
#[cfg_attr(seedbox_disk_abi, path = "disk/request.rs")]
pub mod request;
// Hashing needs sha2, which the standalone QEMU disk library does not link.
#[cfg(not(seedbox_disk_abi))]
mod policy;
// Fault selection hashes its streams and serializes with the machine's
// snapshots; QEMU's devices do not carry disk faults yet.
#[cfg(not(seedbox_disk_abi))]
pub mod ext4;
#[cfg(not(seedbox_disk_abi))]
pub mod fault;

pub const SECTOR: usize = 512;

/// One immutable sector. Writes replace sectors and never mutate them, so
/// captures may share them.
type Sector = Arc<[u8; SECTOR]>;

/// The sector holding `data`. Every all-zero sector is one shared allocation:
/// a guest that preallocates its files writes zero sectors by the hundred
/// thousand, and each would otherwise be allocated, copied and freed wherever
/// a store is written, decoded or dropped.
fn shared(data: &[u8; SECTOR]) -> Sector {
    if *data == [0; SECTOR] {
        ZERO.clone()
    } else {
        Arc::new(*data)
    }
}
static ZERO: std::sync::LazyLock<Sector> = std::sync::LazyLock::new(|| Arc::new([0; SECTOR]));

/// Whether `sector` is the shared all-zero sector. A zero sector some other
/// way is not, so this only ever spares work.
fn shared_zero(sector: &Sector) -> bool {
    Arc::ptr_eq(sector, &ZERO)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The request reaches past the last sector.
    Range,
    /// A transfer length is not a whole number of sectors.
    Alignment,
    /// A base would have no sectors.
    Empty,
}

#[derive(Clone)]
enum Base {
    Zero,
    /// The image and its chunk digests for disk evidence (`policy.rs`),
    /// computed at most once and shared by every capture.
    Image(Arc<[u8]>, Arc<OnceLock<Box<[[u8; 32]]>>>),
}

/// Persistent copy-on-write sparse sector overlay.
///
/// Two-level fixed-fanout chunks (64 sectors = 32 KiB per leaf, 64 leaves =
/// 4096 sectors = 2 MiB per mid node) under a sparse `BTreeMap` keep `clone()`
/// and `drop()` O(written bytes / 2 MiB) instead of O(written sectors), so
/// retained snapshots and rewinds share untouched 2 MiB and 32 KiB subtrees.
const LEAF_BITS: u32 = 6;
const LEAF_LEN: usize = 1 << LEAF_BITS;
const LEAF_MASK: u64 = (LEAF_LEN - 1) as u64;
const MID_BITS: u32 = 6;
const MID_LEN: usize = 1 << MID_BITS;
const MID_MASK: u64 = (MID_LEN - 1) as u64;
const MID_SHIFT: u32 = LEAF_BITS + MID_BITS;

#[derive(Clone)]
struct Leaf {
    sectors: [Option<Sector>; LEAF_LEN],
    count: u8,
}

impl Leaf {
    fn empty() -> Self {
        Self {
            sectors: std::array::from_fn(|_| None),
            count: 0,
        }
    }
}

#[derive(Clone)]
struct Mid {
    leaves: [Option<Arc<Leaf>>; MID_LEN],
    count: u16,
}

impl Mid {
    fn empty() -> Self {
        Self {
            leaves: std::array::from_fn(|_| None),
            count: 0,
        }
    }
}

#[derive(Clone, Default)]
struct Overlay {
    mids: BTreeMap<u64, Arc<Mid>>,
    len: usize,
}

impl Overlay {
    fn new() -> Self {
        Self::default()
    }

    fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn clear(&mut self) {
        self.mids.clear();
        self.len = 0;
    }

    fn get(&self, sector: u64) -> Option<&Sector> {
        let mid = self.mids.get(&(sector >> MID_SHIFT))?;
        let leaf = mid.leaves[((sector >> LEAF_BITS) & MID_MASK) as usize].as_ref()?;
        leaf.sectors[(sector & LEAF_MASK) as usize].as_ref()
    }

    fn insert(&mut self, sector: u64, data: Sector) {
        let mid_key = sector >> MID_SHIFT;
        let mid_idx = ((sector >> LEAF_BITS) & MID_MASK) as usize;
        let leaf_idx = (sector & LEAF_MASK) as usize;
        let mid = Arc::make_mut(
            self.mids
                .entry(mid_key)
                .or_insert_with(|| Arc::new(Mid::empty())),
        );
        let leaf =
            Arc::make_mut(mid.leaves[mid_idx].get_or_insert_with(|| Arc::new(Leaf::empty())));
        let slot = &mut leaf.sectors[leaf_idx];
        if slot.is_none() {
            leaf.count += 1;
            mid.count += 1;
            self.len += 1;
        }
        *slot = Some(data);
    }

    #[cfg(test)]
    fn remove(&mut self, sector: u64) -> Option<Sector> {
        let mid_key = sector >> MID_SHIFT;
        let mid_idx = ((sector >> LEAF_BITS) & MID_MASK) as usize;
        let leaf_idx = (sector & LEAF_MASK) as usize;
        self.get(sector)?;
        let mid = Arc::make_mut(self.mids.get_mut(&mid_key)?);
        let leaf = Arc::make_mut(mid.leaves[mid_idx].as_mut()?);
        let removed = leaf.sectors[leaf_idx].take()?;
        leaf.count -= 1;
        mid.count -= 1;
        self.len -= 1;
        if leaf.count == 0 {
            mid.leaves[mid_idx] = None;
        }
        if mid.count == 0 {
            self.mids.remove(&mid_key);
        }
        Some(removed)
    }

    fn merge_from(&mut self, other: &mut Self) {
        let other_mids = std::mem::take(&mut other.mids);
        other.len = 0;
        for (mid_key, src_mid) in other_mids {
            match self.mids.entry(mid_key) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    self.len += usize::from(src_mid.count);
                    slot.insert(src_mid);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    let dst_mid = Arc::make_mut(slot.get_mut());
                    for (mid_idx, src_leaf) in src_mid.leaves.iter().enumerate() {
                        let Some(src_leaf) = src_leaf else { continue };
                        match &mut dst_mid.leaves[mid_idx] {
                            None => {
                                let added = usize::from(src_leaf.count);
                                dst_mid.leaves[mid_idx] = Some(src_leaf.clone());
                                dst_mid.count += src_leaf.count as u16;
                                self.len += added;
                            }
                            Some(dst_leaf) => {
                                let dst_leaf = Arc::make_mut(dst_leaf);
                                for (leaf_idx, sector) in src_leaf.sectors.iter().enumerate() {
                                    let Some(sector) = sector else { continue };
                                    if dst_leaf.sectors[leaf_idx].is_none() {
                                        dst_leaf.count += 1;
                                        dst_mid.count += 1;
                                        self.len += 1;
                                    }
                                    dst_leaf.sectors[leaf_idx] = Some(sector.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Build from entries in strictly increasing sector order in one linear pass.
    fn from_sorted(entries: impl IntoIterator<Item = (u64, Sector)>) -> Self {
        let mut mids: Vec<(u64, Arc<Mid>)> = Vec::new();
        let mut cur_mid_key: Option<u64> = None;
        let mut cur_mid = Mid::empty();
        let mut cur_leaf_idx: Option<usize> = None;
        let mut cur_leaf = Leaf::empty();
        let mut len = 0usize;

        for (sector, data) in entries {
            let mid_key = sector >> MID_SHIFT;
            let mid_idx = ((sector >> LEAF_BITS) & MID_MASK) as usize;
            let leaf_idx = (sector & LEAF_MASK) as usize;
            if cur_mid_key != Some(mid_key) || cur_leaf_idx != Some(mid_idx) {
                if let Some(prev_leaf) = cur_leaf_idx.take() {
                    cur_mid.count += u16::from(cur_leaf.count);
                    cur_mid.leaves[prev_leaf] =
                        Some(Arc::new(std::mem::replace(&mut cur_leaf, Leaf::empty())));
                }
                if cur_mid_key != Some(mid_key) {
                    if let Some(prev_mid) = cur_mid_key.replace(mid_key) {
                        mids.push((
                            prev_mid,
                            Arc::new(std::mem::replace(&mut cur_mid, Mid::empty())),
                        ));
                    }
                }
                cur_leaf_idx = Some(mid_idx);
            }
            cur_leaf.sectors[leaf_idx] = Some(data);
            cur_leaf.count += 1;
            len += 1;
        }
        if let Some(prev_leaf) = cur_leaf_idx {
            cur_mid.count += u16::from(cur_leaf.count);
            cur_mid.leaves[prev_leaf] = Some(Arc::new(cur_leaf));
        }
        if let Some(prev_mid) = cur_mid_key {
            mids.push((prev_mid, Arc::new(cur_mid)));
        }
        Self {
            mids: BTreeMap::from_iter(mids),
            len,
        }
    }

    fn iter(&self) -> impl Iterator<Item = (u64, &Sector)> {
        self.mids.iter().flat_map(|(&mid_key, mid)| {
            let mid_base = mid_key << MID_SHIFT;
            mid.leaves
                .iter()
                .enumerate()
                .flat_map(move |(m_idx, leaf)| {
                    let leaf_base = mid_base | ((m_idx as u64) << LEAF_BITS);
                    leaf.iter().flat_map(move |leaf| {
                        leaf.sectors
                            .iter()
                            .enumerate()
                            .filter_map(move |(l_idx, slot)| {
                                slot.as_ref().map(|data| (leaf_base | l_idx as u64, data))
                            })
                    })
                })
        })
    }

    #[cfg(not(seedbox_disk_abi))]
    fn range(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, &Sector)> {
        let bounds = (start < end).then(|| (start >> MID_SHIFT)..=((end - 1) >> MID_SHIFT));
        bounds
            .into_iter()
            .flat_map(move |range| self.mids.range(range))
            .flat_map(move |(&mid_key, mid)| {
                let mid_base = mid_key << MID_SHIFT;
                mid.leaves
                    .iter()
                    .enumerate()
                    .flat_map(move |(m_idx, leaf)| {
                        let leaf_base = mid_base | ((m_idx as u64) << LEAF_BITS);
                        let leaf_end = leaf_base + LEAF_LEN as u64;
                        let include = leaf_end > start && leaf_base < end;
                        leaf.iter().filter(move |_| include).flat_map(move |leaf| {
                            let lo = start.saturating_sub(leaf_base) as usize;
                            let hi = end.saturating_sub(leaf_base).min(LEAF_LEN as u64) as usize;
                            leaf.sectors[lo..hi].iter().enumerate().filter_map(
                                move |(off, slot)| {
                                    slot.as_ref()
                                        .map(|data| (leaf_base + (lo + off) as u64, data))
                                },
                            )
                        })
                    })
            })
    }
}

// One backend-neutral store keeps durability semantics in a single place for
// the PV and TCG block devices. It fixes no device latency, boot-end policy,
// wire format or public definition.
#[derive(Clone)]
pub struct Store {
    base: Base,
    capacity: u64,
    durable: Overlay,
    unflushed: Overlay,
    /// Monotonic write-request counter within the current unflushed epoch
    /// (1-based; reset to 0 on flush/discard/crash).
    next_write_seq: u64,
    /// Write-arrival sequence per currently unflushed sector. Wrapped in `Arc`
    /// so `Store::clone()` stays O(1) and `durable` leaves pay zero overhead.
    unflushed_seqs: Arc<BTreeMap<u64, u64>>,
}

impl Store {
    /// A store of `sectors` zero sectors.
    pub fn zeroed(sectors: u64) -> Result<Self, Error> {
        if sectors == 0 {
            return Err(Error::Empty);
        }
        Ok(Self::over(Base::Zero, sectors))
    }

    /// A store over an immutable image of one or more whole sectors. An
    /// `Arc` image is shared, not copied; captures share it too.
    pub fn from_image(image: impl Into<Arc<[u8]>>) -> Result<Self, Error> {
        let image: Arc<[u8]> = image.into();
        if image.is_empty() {
            return Err(Error::Empty);
        }
        if !image.len().is_multiple_of(SECTOR) {
            return Err(Error::Alignment);
        }
        let sectors = (image.len() / SECTOR) as u64;
        Ok(Self::over(Base::Image(image, Arc::default()), sectors))
    }

    fn over(base: Base, capacity: u64) -> Self {
        Self {
            base,
            capacity,
            durable: Overlay::new(),
            unflushed: Overlay::new(),
            next_write_seq: 0,
            unflushed_seqs: Arc::new(BTreeMap::new()),
        }
    }

    /// Sectors held by the two overlays together: what a copy of the store
    /// allocates beyond its shared base.
    pub fn overlay_sectors(&self) -> usize {
        self.durable.len() + self.unflushed.len()
    }

    /// Number of currently dirty (unflushed) 512-byte sectors.
    pub fn unflushed_len(&self) -> usize {
        self.unflushed.len()
    }

    /// Write-arrival sequence of an unflushed sector, or `0` if absent/untagged.
    pub fn unflushed_write_seq(&self, sector: u64) -> u64 {
        self.unflushed_seqs.get(&sector).copied().unwrap_or(0)
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Validate a whole transfer before any effect.
    fn check(&self, sector: u64, length: usize) -> Result<(), Error> {
        if !length.is_multiple_of(SECTOR) {
            return Err(Error::Alignment);
        }
        match sector.checked_add((length / SECTOR) as u64) {
            Some(end) if end <= self.capacity => Ok(()),
            _ => Err(Error::Range),
        }
    }

    fn sector(&self, index: u64) -> &[u8] {
        if let Some(data) = self
            .unflushed
            .get(index)
            .or_else(|| self.durable.get(index))
        {
            return &data[..];
        }
        match &self.base {
            Base::Zero => &[0; SECTOR],
            Base::Image(image, _) => {
                let at = index as usize * SECTOR;
                &image[at..at + SECTOR]
            }
        }
    }

    /// Read whole sectors from `sector`: the latest completed write, flushed
    /// or not. On error `buffer` is unchanged.
    pub fn read(&self, sector: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.check(sector, buffer.len())?;
        // Enumerate the chunks: an open sector range would overflow past u64::MAX.
        for (offset, out) in buffer.as_chunks_mut::<SECTOR>().0.iter_mut().enumerate() {
            out.copy_from_slice(self.sector(sector + offset as u64));
        }
        Ok(())
    }

    /// Complete a write of whole sectors. It stays unflushed until a flush.
    pub fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), Error> {
        self.check(sector, data.len())?;
        if !data.is_empty() {
            self.next_write_seq = self.next_write_seq.saturating_add(1);
            let seq = self.next_write_seq;
            let seqs = Arc::make_mut(&mut self.unflushed_seqs);
            for (offset, chunk) in data.as_chunks::<SECTOR>().0.iter().enumerate() {
                let idx = sector + offset as u64;
                self.unflushed.insert(idx, shared(chunk));
                seqs.insert(idx, seq);
            }
        }
        Ok(())
    }

    /// Complete a flush: every earlier completed write becomes durable.
    pub fn flush(&mut self) {
        self.durable.merge_from(&mut self.unflushed);
        self.next_write_seq = 0;
        if !self.unflushed_seqs.is_empty() {
            self.unflushed_seqs = Arc::new(BTreeMap::new());
        }
    }

    /// Capture the surviving disk after selecting the latest unflushed sectors.
    ///
    /// Visits each latest unflushed sector exactly once in ascending sector
    /// order. Selected sectors become durable in the returned independent
    /// store; all other unflushed sectors are lost. The count is the number
    /// lost, not the number of write requests. The source is unchanged and
    /// this helper draws no randomness: the caller owns the dedicated policy
    /// stream, including the zero-draw default. Reads of actual sector bytes
    /// also permit stopped disk evidence without hashing a snapshot encoding.
    // Boot-end loss needs this ordered selection: cloning and reading alone
    // cannot observe an unflushed overwrite equal to durable bytes.
    pub fn crashed_keeping(&self, survives: impl FnMut(u64, &[u8]) -> bool) -> (Self, u64) {
        let mut next = self.clone();
        let lost = next.crash_keeping(survives);
        (next, lost)
    }

    /// [`Store::crashed_keeping`] on this store itself, returning how many
    /// unflushed sectors were lost. A store that is discarded afterwards
    /// need not be copied to lose its unflushed writes.
    pub fn crash_keeping(&mut self, mut survives: impl FnMut(u64, &[u8]) -> bool) -> u64 {
        let mut lost = 0;
        let unflushed = std::mem::take(&mut self.unflushed);
        self.next_write_seq = 0;
        if !self.unflushed_seqs.is_empty() {
            self.unflushed_seqs = Arc::new(BTreeMap::new());
        }
        for (sector, bytes) in unflushed.iter() {
            if survives(sector, &bytes[..]) {
                self.durable.insert(sector, bytes.clone());
            } else {
                lost += 1;
            }
        }
        lost
    }

    /// Drop every unflushed write; durable data and the base are kept.
    pub fn discard_unflushed(&mut self) {
        self.unflushed.clear();
        self.next_write_seq = 0;
        if !self.unflushed_seqs.is_empty() {
            self.unflushed_seqs = Arc::new(BTreeMap::new());
        }
    }
}

#[cfg(test)]
mod tests;
