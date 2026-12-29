//! Seeded boot-end loss and stopped disk evidence, shared by both backends.
use super::{Base, Error, Store, SECTOR};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

/// Sectors in one stable-contents chunk of disk evidence (1 MiB).
const CHUNK: u64 = 2048;

impl Store {
    /// Digest of the actual stable sectors and the ordered latest unflushed
    /// sectors, never of a snapshot encoding. `torn` is the policy's
    /// torn-write setting, which selects how a crash would treat them.
    ///
    /// Stable sectors enter as the SHA-256 of each `CHUNK` of them in order,
    /// so equal contents give equal digests however they were written. Only
    /// chunks with durable writes are hashed here; the others reuse the
    /// constant digest of a zero chunk, or their image's chunk digest,
    /// computed once per image.
    pub fn state_digest(&self, torn: bool) -> Result<String, Error> {
        let mut volatile = Sha256::new();
        let mut count = 0u64;
        for (sector, bytes) in self.unflushed.iter() {
            volatile.update(sector.to_le_bytes());
            volatile.update(&bytes[..]);
            count += 1;
        }
        let mut all = Sha256::new();
        all.update(b"seedbox-disk-state-v1");
        all.update(self.capacity().to_le_bytes());
        all.update([u8::from(torn)]);
        // Unflushed writes belong only to the separate stream below; a
        // durable zero overwrite still replaces its base sector.
        let mut next = 0;
        let mut durable = self.durable.iter().peekable();
        while let Some(&(first, _)) = durable.peek() {
            let chunk = first / CHUNK;
            self.base_chunks(&mut all, next, chunk);
            let start = chunk * CHUNK;
            let end = start + CHUNK.min(self.capacity() - start);
            // A chunk whose durable writes are all the shared zero sector,
            // over a zero base, is a zero chunk: its digest is the constant
            // one, without hashing a megabyte of zeros to find that out. A
            // preallocated file is hundreds of such chunks.
            if matches!(self.base, Base::Zero)
                && self
                    .durable
                    .range(start, end)
                    .all(|(_, bytes)| super::shared_zero(bytes))
            {
                while durable.next_if(|&(index, _)| index < end).is_some() {}
                self.base_chunks(&mut all, chunk, chunk + 1);
                next = chunk + 1;
                continue;
            }
            let mut digest = Sha256::new();
            let mut at = start;
            while let Some((index, bytes)) = durable.next_if(|&(index, _)| index < end) {
                self.digest_base(&mut digest, at, index);
                digest.update(&bytes[..]);
                at = index + 1;
            }
            self.digest_base(&mut digest, at, end);
            all.update(digest.finalize());
            next = chunk + 1;
        }
        self.base_chunks(&mut all, next, self.capacity().div_ceil(CHUNK));
        all.update(count.to_le_bytes());
        all.update(volatile.finalize());
        Ok(crate::machine::hex(&all.finalize()))
    }

    /// Add the base digests of chunks `start..end`, none with durable writes.
    fn base_chunks(&self, all: &mut Sha256, start: u64, end: u64) {
        match &self.base {
            Base::Image(image, chunks) => {
                let chunks = chunks.get_or_init(|| {
                    image
                        .chunks(CHUNK as usize * SECTOR)
                        .map(|chunk| Sha256::digest(chunk).into())
                        .collect()
                });
                for digest in &chunks[start as usize..end as usize] {
                    all.update(digest);
                }
            }
            Base::Zero => {
                static WHOLE: LazyLock<[u8; 32]> = LazyLock::new(|| zeros(CHUNK));
                let whole = self.capacity() / CHUNK;
                for chunk in start..end {
                    if chunk < whole {
                        all.update(*WHOLE);
                    } else {
                        // Only the last chunk can be partial.
                        all.update(zeros(self.capacity() % CHUNK));
                    }
                }
            }
        }
    }

    fn digest_base(&self, digest: &mut Sha256, start: u64, end: u64) {
        match &self.base {
            Base::Image(image, _) => {
                // Image capacity is derived from its addressable byte length.
                digest.update(&image[start as usize * SECTOR..end as usize * SECTOR]);
            }
            Base::Zero => zero_fill(digest, end - start),
        }
    }

    /// Crash at the end of `boot`. Without `torn` (the policy seed and machine
    /// name) every unflushed sector is lost and no randomness is drawn. With
    /// it, each unflushed sector in ascending order survives with probability
    /// one half, drawn from the dedicated `disk-loss/<name>/<boot>` stream.
    pub fn crash(&self, torn: Option<(u64, &str)>, boot: u64) -> Result<(Self, u64), &'static str> {
        self.crash_survivors(torn, boot)
            .map(|(next, lost, _)| (next, lost))
    }

    /// Digest of the durable sectors and base only, ignoring any unflushed
    /// writes. Used by search state abstraction to detect replica durable-disk
    /// equality partitions without conflating volatile writeback buffers.
    pub fn durable_digest(&self) -> String {
        let mut all = Sha256::new();
        all.update(b"seedbox-disk-durable-v1");
        all.update(self.capacity().to_le_bytes());
        let mut next = 0;
        let mut durable = self.durable.iter().peekable();
        while let Some(&(first, _)) = durable.peek() {
            let chunk = first / CHUNK;
            self.base_chunks(&mut all, next, chunk);
            let start = chunk * CHUNK;
            let end = start + CHUNK.min(self.capacity() - start);
            if matches!(self.base, Base::Zero)
                && self
                    .durable
                    .range(start, end)
                    .all(|(_, bytes)| super::shared_zero(bytes))
            {
                while durable.next_if(|&(index, _)| index < end).is_some() {}
                self.base_chunks(&mut all, chunk, chunk + 1);
                next = chunk + 1;
                continue;
            }
            let mut digest = Sha256::new();
            let mut at = start;
            while let Some((index, bytes)) = durable.next_if(|&(index, _)| index < end) {
                self.digest_base(&mut digest, at, index);
                digest.update(&bytes[..]);
                at = index + 1;
            }
            self.digest_base(&mut digest, at, end);
            all.update(digest.finalize());
            next = chunk + 1;
        }
        self.base_chunks(&mut all, next, self.capacity().div_ceil(CHUNK));
        crate::machine::hex(&all.finalize())
    }

    /// Preview `(mode, lost_sectors, surviving_state_digest)` for each crash
    /// mode without mutating `self` or drawing randomness.
    pub fn preview_crash_modes(
        &self,
        modes: &[crate::pv::CrashDiskMode],
        torn_flag: bool,
    ) -> Result<Vec<(crate::pv::CrashDiskMode, u64, String)>, Error> {
        let mut out = Vec::with_capacity(modes.len());
        for &mode in modes {
            let (next, lost, _) = self
                .crash_survivors_with_mode(None, Some(mode), 0)
                .expect("mode preview never draws randomness");
            let digest = next.state_digest(torn_flag)?;
            out.push((mode, lost, digest));
        }
        Ok(out)
    }

    /// [`Store::crash_survivors`], with an optional structured [`CrashDiskMode`]
    /// override. When `mode` is `None`, delegates identically to
    /// [`Store::crash_survivors`]. When `Some`, deterministically selects
    /// surviving unflushed sectors without drawing randomness.
    pub fn crash_survivors_with_mode(
        &self,
        torn: Option<(u64, &str)>,
        mode: Option<crate::pv::CrashDiskMode>,
        boot: u64,
    ) -> Result<(Self, u64, Vec<u64>), &'static str> {
        let Some(mode) = mode else {
            return self.crash_survivors(torn, boot);
        };
        use crate::pv::CrashDiskMode;
        let total = self.unflushed.len() as u64;
        // Precompute distinct write-arrival sequences in chronological order
        // when a write-order mode is requested.
        let ordered_seqs: Vec<u64> = match mode {
            CrashDiskMode::WriteOrderPrefixPermille { .. }
            | CrashDiskMode::WriteOrderSuffixPermille { .. }
            | CrashDiskMode::KeepLastWriteRequest => {
                let mut seqs: Vec<u64> = self
                    .unflushed
                    .iter()
                    .map(|(sector, _)| self.unflushed_write_seq(sector))
                    .collect();
                seqs.sort_unstable();
                seqs.dedup();
                seqs
            }
            _ => Vec::new(),
        };
        let has_seqs = ordered_seqs.iter().any(|&s| s > 0);
        let mut idx = 0u64;
        let mut survivors = Vec::new();
        let (next, lost) = self.crashed_keeping(|sector, _| {
            let cur = idx;
            idx += 1;
            let keep = match mode {
                CrashDiskMode::AllLost => false,
                CrashDiskMode::PrefixPermille { permille } => {
                    let cut = (total.saturating_mul(u64::from(permille.min(1000)))) / 1000;
                    cur < cut
                }
                CrashDiskMode::SuffixPermille { permille } => {
                    let keep_n = (total.saturating_mul(u64::from(permille.min(1000)))) / 1000;
                    cur >= total.saturating_sub(keep_n)
                }
                CrashDiskMode::DropWindowPermille {
                    start_permille,
                    drop_permille,
                } => {
                    let s = (total.saturating_mul(u64::from(start_permille.min(1000)))) / 1000;
                    let e_pm = start_permille.saturating_add(drop_permille).min(1000);
                    let e = (total.saturating_mul(u64::from(e_pm))) / 1000;
                    !(cur >= s && cur < e)
                }
                CrashDiskMode::Tear4k { keep_upper } => ((sector % 8) >= 4) == keep_upper,
                CrashDiskMode::WriteOrderPrefixPermille { permille } => {
                    if !has_seqs {
                        let cut = (total.saturating_mul(u64::from(permille.min(1000)))) / 1000;
                        cur < cut
                    } else {
                        let n_seqs = ordered_seqs.len() as u64;
                        let keep_n = (n_seqs.saturating_mul(u64::from(permille.min(1000)))) / 1000;
                        let seq = self.unflushed_write_seq(sector);
                        ordered_seqs
                            .binary_search(&seq)
                            .is_ok_and(|pos| (pos as u64) < keep_n)
                    }
                }
                CrashDiskMode::WriteOrderSuffixPermille { permille } => {
                    if !has_seqs {
                        let keep_n = (total.saturating_mul(u64::from(permille.min(1000)))) / 1000;
                        cur >= total.saturating_sub(keep_n)
                    } else {
                        let n_seqs = ordered_seqs.len() as u64;
                        let keep_n = (n_seqs.saturating_mul(u64::from(permille.min(1000)))) / 1000;
                        let seq = self.unflushed_write_seq(sector);
                        ordered_seqs
                            .binary_search(&seq)
                            .is_ok_and(|pos| (pos as u64) >= n_seqs.saturating_sub(keep_n))
                    }
                }
                CrashDiskMode::KeepLastWriteRequest => {
                    if !has_seqs {
                        cur + 1 == total
                    } else {
                        let last = ordered_seqs.last().copied().unwrap_or(0);
                        self.unflushed_write_seq(sector) == last
                    }
                }
            };
            if keep {
                survivors.push(sector);
            }
            keep
        });
        Ok((next, lost, survivors))
    }

    /// [`Store::crash`], also returning the unflushed sectors that survived,
    /// ascending: with the store they select the same loss again
    /// ([`Store::crashed_keeping`]) without the policy.
    pub fn crash_survivors(
        &self,
        torn: Option<(u64, &str)>,
        boot: u64,
    ) -> Result<(Self, u64, Vec<u64>), &'static str> {
        let Some((seed, name)) = torn else {
            let (next, lost) = self.crashed_keeping(|_, _| false);
            return Ok((next, lost, Vec::new()));
        };
        let mut key = Sha256::new();
        key.update(b"seedbox-v1");
        key.update(seed.to_le_bytes());
        key.update(format!("disk-loss/{name}/{boot}").as_bytes());
        let key = key.finalize();
        let mut counter = 0u64;
        let mut overflow = false;
        let mut survivors = Vec::new();
        let (next, lost) = self.crashed_keeping(|sector, _| {
            let Some(next) = counter.checked_add(1) else {
                overflow = true;
                return false;
            };
            let mut draw = Sha256::new();
            draw.update(key);
            draw.update(counter.to_le_bytes());
            counter = next;
            let bytes = draw.finalize();
            let draw = u64::from_le_bytes(bytes[..8].try_into().expect("eight digest bytes"));
            // An f64 fraction compared with 0.5; its rounding near 0.5 is part
            // of the defined stream, so do not replace it with a bit test.
            let survives = (draw as f64 / (u64::MAX as f64 + 1.0)) < 0.5;
            if survives {
                survivors.push(sector);
            }
            survives
        });
        if overflow {
            return Err("disk-loss counter overflow");
        }
        Ok((next, lost, survivors))
    }
}

/// The SHA-256 of `sectors` zero sectors.
fn zeros(sectors: u64) -> [u8; 32] {
    let mut digest = Sha256::new();
    zero_fill(&mut digest, sectors);
    digest.finalize().into()
}

fn zero_fill(digest: &mut Sha256, sectors: u64) {
    static ZERO: [u8; 64 * 1024] = [0; 64 * 1024];
    const SECTORS: u64 = (ZERO.len() / SECTOR) as u64;
    let mut remaining = sectors;
    while remaining >= SECTORS {
        digest.update(&ZERO[..]);
        remaining -= SECTORS;
    }
    digest.update(&ZERO[..remaining as usize * SECTOR]);
}

#[cfg(test)]
mod tests;
