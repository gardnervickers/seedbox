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
#[cfg(not(seedbox_disk_abi))]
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

// One backend-neutral store keeps durability semantics in a single place for
// the PV and TCG block devices. It fixes no device latency, boot-end policy,
// wire format or public definition.
#[derive(Clone)]
pub struct Store {
    base: Base,
    capacity: u64,
    durable: BTreeMap<u64, Sector>,
    unflushed: BTreeMap<u64, Sector>,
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
            durable: BTreeMap::new(),
            unflushed: BTreeMap::new(),
        }
    }

    /// Sectors held by the two overlays together: what a copy of the store
    /// allocates beyond its shared base.
    pub fn overlay_sectors(&self) -> usize {
        self.durable.len() + self.unflushed.len()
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
            .get(&index)
            .or_else(|| self.durable.get(&index))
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
        for (offset, chunk) in data.as_chunks::<SECTOR>().0.iter().enumerate() {
            self.unflushed.insert(sector + offset as u64, shared(chunk));
        }
        Ok(())
    }

    /// Complete a flush: every earlier completed write becomes durable.
    pub fn flush(&mut self) {
        self.durable.append(&mut self.unflushed);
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
        for (sector, bytes) in std::mem::take(&mut self.unflushed) {
            if survives(sector, &bytes[..]) {
                self.durable.insert(sector, bytes);
            } else {
                lost += 1;
            }
        }
        lost
    }

    /// Drop every unflushed write; durable data and the base are kept.
    pub fn discard_unflushed(&mut self) {
        self.unflushed.clear();
    }
}

#[cfg(test)]
mod tests;
