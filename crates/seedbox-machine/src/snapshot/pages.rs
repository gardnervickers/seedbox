//! Page runs: a memory image cut into 4 KiB units on every architecture.
//! Each unit is zero, a repeat of the last stored unit, or stored. A run list
//! is a LE u64 run count, then one `(kind u8, count LE u32)` pair per run,
//! then the SHA-256 of the count and runs; the stored units follow it,
//! concatenated, in order. The digest covers what the zstd frame's checksum
//! does not: a changed run would otherwise rearrange restored memory.
//!
//! A run list is validated whole, against the image's unit count and its
//! digest, before any unit is written.
use super::{CodecError, Result};
use sha2::{Digest, Sha256};
use std::io::{self, Read};

/// Bytes in one unit.
pub const UNIT: usize = 4096;
const ZERO: u8 = 0;
const REPEAT: u8 = 1;
const STORED: u8 = 2;
/// Bytes of one encoded run.
pub const RUN_BYTES: u64 = 5;
/// Bytes of a run list without its runs: the count and the digest.
pub const LIST_BYTES: u64 = 8 + 32;

/// What a run of units holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Zero,
    /// Each unit equals the last stored unit before the run.
    Repeat,
    Stored,
}
impl Kind {
    fn tag(self) -> u8 {
        match self {
            Self::Zero => ZERO,
            Self::Repeat => REPEAT,
            Self::Stored => STORED,
        }
    }
}

/// Maximal runs of one kind, in image order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Runs {
    runs: Vec<(Kind, u32)>,
    units: u64,
    stored: u64,
}
impl Runs {
    pub fn units(&self) -> u64 {
        self.units
    }
    /// Units that are stored, which is how many follow the run list.
    pub fn stored(&self) -> u64 {
        self.stored
    }
    pub fn iter(&self) -> impl Iterator<Item = (Kind, u32)> + '_ {
        self.runs.iter().copied()
    }
    /// The encoded run list's length.
    pub fn encoded_len(&self) -> u64 {
        LIST_BYTES + RUN_BYTES * self.runs.len() as u64
    }
    pub fn write(&self, out: &mut impl io::Write) -> io::Result<()> {
        let mut digest = Sha256::new();
        let mut put = |bytes: &[u8]| {
            digest.update(bytes);
            out.write_all(bytes)
        };
        put(&(self.runs.len() as u64).to_le_bytes())?;
        for &(kind, count) in &self.runs {
            put(&[kind.tag()])?;
            put(&count.to_le_bytes())?;
        }
        out.write_all(&digest.finalize())
    }
    /// Read the run count of a list of at most `limit` encoded bytes for
    /// `units` units: no more runs than either allows. The caller charges
    /// the count, as items and storage, before [`Runs::read`] reserves it.
    pub fn count(input: &mut impl Read, limit: u64, units: u64) -> Result<u64> {
        if limit < LIST_BYTES {
            return Err(CodecError::Invalid("page run count"));
        }
        let mut count = [0u8; 8];
        exact(input, &mut count)?;
        let count = u64::from_le_bytes(count);
        if count > (limit - LIST_BYTES) / RUN_BYTES || count > units {
            return Err(CodecError::Invalid("page run count"));
        }
        Ok(count)
    }
    /// Read the `count` runs after [`Runs::count`], which must cover exactly
    /// `units` units, and the list's digest.
    pub fn read(input: &mut impl Read, count: u64, units: u64) -> Result<Self> {
        let mut runs = Runs::default();
        runs.runs
            .try_reserve_exact(count as usize)
            .map_err(|_| CodecError::Limit("allocation failed"))?;
        let mut digest = Sha256::new();
        digest.update(count.to_le_bytes());
        let mut previous = None;
        // Runs are read a block at a time: a restore reads the list from an
        // unbuffered file section.
        let mut block = vec![0u8; RUN_BYTES as usize * 4096];
        let (mut at, mut end, mut left) = (0, 0, count);
        for _ in 0..count {
            if at == end {
                end = (left.min(4096) * RUN_BYTES) as usize;
                exact(input, &mut block[..end])?;
                digest.update(&block[..end]);
                left -= end as u64 / RUN_BYTES;
                at = 0;
            }
            let run = &block[at..at + RUN_BYTES as usize];
            at += RUN_BYTES as usize;
            let kind = match run[0] {
                ZERO => Kind::Zero,
                REPEAT => Kind::Repeat,
                STORED => Kind::Stored,
                _ => return Err(CodecError::Invalid("page run kind")),
            };
            let n = u32::from_le_bytes(run[1..].try_into().expect("four bytes"));
            // Runs are maximal, so equal neighbours never occur; a repeat
            // needs a stored unit before it.
            if n == 0 || previous == Some(kind) || (kind == Kind::Repeat && runs.stored == 0) {
                return Err(CodecError::Invalid("page run"));
            }
            previous = Some(kind);
            runs.units += u64::from(n);
            if kind == Kind::Stored {
                runs.stored += u64::from(n);
            }
            if runs.units > units {
                return Err(CodecError::Invalid("page runs exceed the body"));
            }
            runs.runs.push((kind, n));
        }
        if runs.units != units {
            return Err(CodecError::Invalid("page runs do not cover the body"));
        }
        let mut expected = [0u8; 32];
        exact(input, &mut expected)?;
        if digest.finalize()[..] != expected {
            return Err(CodecError::Invalid("page run list digest"));
        }
        Ok(runs)
    }
    /// Write the units these runs describe into `out`, which must already be
    /// zero, reading stored units from `stored` in order.
    pub fn expand(&self, stored: &mut impl Read, out: &mut [u8]) -> Result<()> {
        if out.len() as u64 != self.units * UNIT as u64 {
            return Err(CodecError::Invalid("page run body length"));
        }
        let mut at = 0usize;
        let mut last = None;
        for &(kind, count) in &self.runs {
            let length = count as usize * UNIT;
            match kind {
                Kind::Zero => {}
                Kind::Stored => {
                    stored.read_exact(&mut out[at..at + length])?;
                    last = Some(at + length - UNIT);
                }
                Kind::Repeat => {
                    let last = last.expect("validated: a repeat follows a stored unit");
                    for unit in 0..count as usize {
                        out.copy_within(last..last + UNIT, at + unit * UNIT);
                    }
                }
            }
            at += length;
        }
        Ok(())
    }
}

/// Read part of a run list: one that ends early is invalid, not an I/O
/// failure. Other read errors stay I/O errors.
fn exact(input: &mut impl Read, bytes: &mut [u8]) -> Result<()> {
    input.read_exact(bytes).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => CodecError::Invalid("truncated page run list"),
        _ => e.into(),
    })
}

/// Classifies an image's units in order as its bytes are pushed.
#[derive(Default)]
pub struct Scanner {
    runs: Runs,
    last: Option<Box<[u8; UNIT]>>,
}
impl Scanner {
    pub fn new() -> Self {
        Self::default()
    }
    /// Classify `bytes`, a whole number of units that follow everything
    /// pushed before, calling `stored` with the range of each span of stored
    /// units within `bytes`, in order.
    pub fn push(
        &mut self,
        bytes: &[u8],
        mut stored: impl FnMut(std::ops::Range<usize>) -> io::Result<()>,
    ) -> io::Result<()> {
        if !bytes.len().is_multiple_of(UNIT) {
            return Err(io::Error::other("page runs need whole units"));
        }
        let mut span: Option<usize> = None;
        for (index, unit) in bytes.as_chunks::<UNIT>().0.iter().enumerate() {
            let kind = if unit.iter().all(|&b| b == 0) {
                Kind::Zero
            } else if self.last.as_deref() == Some(unit) {
                Kind::Repeat
            } else {
                Kind::Stored
            };
            match (kind, span) {
                (Kind::Stored, None) => span = Some(index * UNIT),
                (Kind::Stored, Some(_)) => {}
                (_, Some(start)) => {
                    stored(start..index * UNIT)?;
                    span = None;
                }
                (_, None) => {}
            }
            if kind == Kind::Stored {
                self.last
                    .get_or_insert_with(|| Box::new([0; UNIT]))
                    .copy_from_slice(unit);
            }
            self.add(kind)?;
        }
        if let Some(start) = span {
            stored(start..bytes.len())?;
        }
        Ok(())
    }
    fn add(&mut self, kind: Kind) -> io::Result<()> {
        let runs = &mut self.runs;
        runs.units += 1;
        if kind == Kind::Stored {
            runs.stored += 1;
        }
        match runs.runs.last_mut() {
            // 2^32 units are 16 TiB, more than any machine's memory.
            Some((last, count)) if *last == kind => {
                *count = count
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("page run too long"))?
            }
            _ => runs.runs.push((kind, 1)),
        }
        Ok(())
    }
    pub fn finish(self) -> Runs {
        self.runs
    }
}

#[cfg(test)]
mod tests;
