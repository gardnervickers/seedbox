//! Private `SBXSTOR3` encoding of a store's two overlays, never its base.
//!
//! Layout, little-endian: the magic `SBXSTOR3`; capacity in sectors (u64);
//! then the durable layer and the unflushed layer; then `next_write_seq` (u64)
//! followed by one `write_seq` (u64) per unflushed sector in ascending sector
//! order. Each layer is its sector
//! count (u64), how many of those sectors are all zero (u64), the zero
//! sectors' indices (u64 each), then the other sectors' entries of sector
//! index (u64) and 512 data bytes. Each list is in strictly increasing sector
//! order and the two share no sector. An all-zero sector is its index alone:
//! a disk a guest preallocated is nearly all zero sectors, and a machine's
//! disk passes between boots, snapshots and captures in this form. The base
//! stays with its owner: whole-machine snapshots retain it next to this
//! encoding, which alone is incomplete.
//!
//! Decoding validates everything before replacing either overlay. Counts are
//! bounded by the remaining input and the capacity before any allocation;
//! wrong magic or capacity, truncation, trailing bytes, duplicate, unordered
//! or out-of-range sectors are errors that leave the store unchanged.

// Overlays cross process boundaries (QEMU migration,
// boot inputs, exports, PV captures) while each owner keeps the immutable
// base; a private versioned encoding with exact validation is the narrowest.

use super::{Overlay, Sector, Store, SECTOR};
use std::{collections::BTreeMap, sync::Arc};

const MAGIC: &[u8; 8] = b"SBXSTOR3";
const ENTRY: usize = 8 + SECTOR;
static ZEROS: [u8; SECTOR] = [0; SECTOR];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecError {
    Magic,
    Capacity,
    Truncated,
    Count,
    Order,
    Range,
    Trailing,
}

/// The length of an encoding with both layers empty, the shortest valid one.
pub const ENCODED_EMPTY: usize = 56;

/// The longest valid encoding for `capacity` sectors: both layers full of
/// nonzero sectors, plus `write_seq` for every unflushed sector.
pub fn encoded_limit(capacity: u64) -> u128 {
    ENCODED_EMPTY as u128 + u128::from(capacity) * (2 * ENTRY as u128 + 8)
}

/// Validate one complete `SBXSTOR3` encoding without allocating or changing data.
///
/// Uses the same framing, count, sector-order/range and trailing-byte checks as
/// [`Store::replace_overlays`], with identical errors for the same capacity.
/// `capacity` is a sector count, not a byte length. The caller must first
/// validate that it is nonzero and matches its independently owned base. This
/// scanner only compares the encoded capacity to that supplied value; it does
/// not validate a base or impose byte-representability or host-memory limits.
/// All nonzero `u64` capacities supported by [`Store::zeroed`] remain valid.
///
/// Both layers may contain the same sector. Zero-filled sectors are data, not
/// holes; empty layers do not imply an empty or zero-filled base. The base is
/// never present in this encoding and stays with its owner.
// Offline decoders in both backends validate structure without building
// temporary overlay maps; this borrowed scan shares restore's rules.
pub fn validate_overlays(bytes: &[u8], capacity: u64) -> Result<(), CodecError> {
    walk(bytes, capacity, |_, _, _| {}, |_| {}, |_| {})
}

impl Store {
    /// Encode both overlays; this never flushes or changes the store.
    pub fn encode_overlays(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.write_overlays(&mut bytes)
            .expect("a vector takes every write");
        bytes
    }

    /// Write the encoding [`Store::encode_overlays`] returns. A written disk
    /// encodes to hundreds of MB; a buffered file takes them without the
    /// whole encoding in memory first.
    pub fn write_overlays(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(MAGIC)?;
        out.write_all(&self.capacity.to_le_bytes())?;
        for layer in [&self.durable, &self.unflushed] {
            let zeros = layer.iter().filter(|(_, data)| zero(data)).count();
            out.write_all(&(layer.len() as u64).to_le_bytes())?;
            out.write_all(&(zeros as u64).to_le_bytes())?;
            for (sector, data) in layer.iter() {
                if zero(data) {
                    out.write_all(&sector.to_le_bytes())?;
                }
            }
            for (sector, data) in layer.iter() {
                if !zero(data) {
                    out.write_all(&sector.to_le_bytes())?;
                    out.write_all(&data[..])?;
                }
            }
        }
        out.write_all(&self.next_write_seq.to_le_bytes())?;
        for (sector, _) in self.unflushed.iter() {
            out.write_all(&self.unflushed_write_seq(sector).to_le_bytes())?;
        }
        Ok(())
    }

    /// A copy of this store whose overlays are the unflushed layer of the
    /// encoding in `file` and nothing else: what a boot-end loss draws on
    /// ([`Store::crash_survivors`]). The durable entries are skipped unread,
    /// so a disk of hundreds of MB costs its unflushed sectors only; whoever
    /// decodes the whole encoding validates the rest.
    pub fn unflushed_layer(
        &self,
        file: &mut (impl std::io::Read + std::io::Seek),
    ) -> std::io::Result<Self> {
        let invalid = |error: CodecError| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{error:?}"))
        };
        let mut head = [0; 24];
        file.read_exact(&mut head)?;
        let word = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().expect("a word"));
        if &head[..8] != MAGIC {
            return Err(invalid(CodecError::Magic));
        }
        if word(8) != self.capacity {
            return Err(invalid(CodecError::Capacity));
        }
        let durable = word(16);
        if durable > self.capacity {
            return Err(invalid(CodecError::Count));
        }
        // The durable layer's bytes: its zero sectors' indices and then the
        // entries of the others.
        let mut zeros = [0; 8];
        file.read_exact(&mut zeros)?;
        let zeros = u64::from_le_bytes(zeros);
        if zeros > durable {
            return Err(invalid(CodecError::Count));
        }
        let skip = u128::from(zeros) * 8 + u128::from(durable - zeros) * ENTRY as u128;
        let skip = i64::try_from(skip).map_err(|_| invalid(CodecError::Count))?;
        file.seek(std::io::SeekFrom::Current(skip))?;
        // The unflushed layer, re-framed as an encoding with no durable one.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&head[..8]);
        bytes.extend_from_slice(&self.capacity.to_le_bytes());
        bytes.extend_from_slice(&[0; 16]);
        file.read_to_end(&mut bytes)?;
        let mut store = self.clone();
        store.replace_overlays(&bytes).map_err(invalid)?;
        Ok(store)
    }

    /// Replace both overlays with a validated encoding for this capacity.
    pub fn replace_overlays(&mut self, bytes: &[u8]) -> Result<(), CodecError> {
        // `walk` admits a layer only in strictly increasing sector order, so
        // each map is built in bulk from its validated entries. A machine
        // with a large written disk decodes every sector at each boot and
        // boot end; one tree insertion per sector was most of that time.
        // Nothing is replaced unless the whole encoding is valid.
        let mut layers: [Vec<(u64, Sector)>; 2] = [Vec::new(), Vec::new()];
        let mut next_write_seq = 0u64;
        let mut seq_values = Vec::new();
        walk(
            bytes,
            self.capacity,
            |layer, sector, data| {
                layers[layer].push((sector, super::shared(data)));
            },
            |next| next_write_seq = next,
            |seq| seq_values.push(seq),
        )?;
        let mut seqs = BTreeMap::new();
        for ((sector, _), seq) in layers[1].iter().zip(seq_values) {
            if seq != 0 {
                seqs.insert(*sector, seq);
            }
        }
        let [durable, unflushed] = layers.map(Overlay::from_sorted);
        (self.durable, self.unflushed) = (durable, unflushed);
        self.next_write_seq = next_write_seq;
        self.unflushed_seqs = Arc::new(seqs);
        Ok(())
    }
}

// Two concrete consumers: validation ignores borrowed entries; restoration
// copies them into temporary maps and commits only after the complete scan.
fn walk(
    bytes: &[u8],
    capacity: u64,
    mut visit: impl FnMut(usize, u64, &[u8; SECTOR]),
    mut on_next_seq: impl FnMut(u64),
    mut on_write_seq: impl FnMut(u64),
) -> Result<(), CodecError> {
    let mut input = Input(bytes);
    if input.take(MAGIC.len())? != MAGIC {
        return Err(CodecError::Magic);
    }
    if input.word()? != capacity {
        return Err(CodecError::Capacity);
    }
    let mut unflushed_count = 0u64;
    for layer in 0..2 {
        let count = input.layer(capacity, |sector, data| visit(layer, sector, data))?;
        if layer == 1 {
            unflushed_count = count;
        }
    }
    on_next_seq(input.word()?);
    if u128::from(unflushed_count) * 8 > input.0.len() as u128 {
        return Err(CodecError::Truncated);
    }
    for _ in 0..unflushed_count {
        on_write_seq(input.word()?);
    }
    if !input.0.is_empty() {
        return Err(CodecError::Trailing);
    }
    Ok(())
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], CodecError> {
        if self.0.len() < length {
            return Err(CodecError::Truncated);
        }
        let (taken, rest) = self.0.split_at(length);
        self.0 = rest;
        Ok(taken)
    }

    fn word(&mut self) -> Result<u64, CodecError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("eight bytes"),
        ))
    }

    /// One layer: its zero sectors and its other sectors, visited together
    /// in strictly increasing sector order.
    fn layer(
        &mut self,
        capacity: u64,
        mut visit: impl FnMut(u64, &'a [u8; SECTOR]),
    ) -> Result<u64, CodecError> {
        let count = self.word()?;
        let zeros = self.word()?;
        if count > capacity
            || zeros > count
            || u128::from(zeros) * 8 + u128::from(count - zeros) * ENTRY as u128
                > self.0.len() as u128
        {
            return Err(CodecError::Count);
        }
        let mut zero = Input(self.take(zeros as usize * 8)?);
        let mut previous = None;
        let mut admit = |sector: u64| {
            if sector >= capacity {
                return Err(CodecError::Range);
            }
            if previous.is_some_and(|p| sector <= p) {
                return Err(CodecError::Order);
            }
            previous = Some(sector);
            Ok(())
        };
        let mut next_zero = match zero.0.is_empty() {
            true => None,
            false => Some(zero.word()?),
        };
        for _ in 0..count - zeros {
            let sector = self.word()?;
            // The zero sectors before this one; one equal to it is a
            // duplicate, which the order check refuses.
            while let Some(index) = next_zero.filter(|&index| index <= sector) {
                admit(index)?;
                visit(index, &ZEROS);
                next_zero = match zero.0.is_empty() {
                    true => None,
                    false => Some(zero.word()?),
                };
            }
            admit(sector)?;
            let data: &[u8; SECTOR] = self.take(SECTOR)?.try_into().expect("one sector");
            visit(sector, data);
        }
        while let Some(index) = next_zero {
            admit(index)?;
            visit(index, &ZEROS);
            next_zero = match zero.0.is_empty() {
                true => None,
                false => Some(zero.word()?),
            };
        }
        Ok(count)
    }
}

/// Whether a sector is all zero: the shared zero allocation, or equal to it.
fn zero(data: &Sector) -> bool {
    super::shared_zero(data) || data[..] == ZEROS
}

#[cfg(test)]
mod tests;
