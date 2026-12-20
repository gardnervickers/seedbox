// SPDX-License-Identifier: GPL-2.0
//! Private launch record shared by the host, guest init and kernel.
//! The period and image length are little-endian, independent of the host.

pub const RUNTIME: u32 = 0x6000;
pub const COMPILER: u32 = RUNTIME + 0x200;
pub const INDEX: u32 = 0x10000;
pub const IMAGE_SIZE: core::ops::RangeInclusive<u64> =
    (COMPILER - RUNTIME + 4) as u64..=(INDEX - RUNTIME) as u64;

const AMD64: [u8; 8] = *b"SBXAMD1\0";
const MAGIC: [u8; 8] = *b"SBXARM1\0";

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Launch {
    period: u32,
    image_size: u32,
}

impl Launch {
    pub fn new(period: u64, image_size: u64) -> Option<Self> {
        if !(1..=u64::from(u32::MAX)).contains(&period) || !IMAGE_SIZE.contains(&image_size) {
            return None;
        }
        Some(Self {
            period: period as u32,
            image_size: image_size as u32,
        })
    }

    /// AMD64 embeds its compiler in the kernel and carries no image.
    pub fn amd64(period: u32) -> Option<Self> {
        (period != 0).then_some(Self {
            period,
            image_size: 0,
        })
    }

    pub fn decode_amd64(bytes: &[u8; 16]) -> Option<Self> {
        if bytes[..8] != AMD64 || bytes[12..] != [0; 4] {
            return None;
        }
        Self::amd64(u32::from_le_bytes(bytes[8..12].try_into().ok()?))
    }

    pub fn period(self) -> u32 {
        self.period
    }

    pub fn image_size(self) -> u32 {
        self.image_size
    }

    pub fn encode(self) -> [u8; 16] {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(if self.image_size == 0 { &AMD64 } else { &MAGIC });
        bytes[8..12].copy_from_slice(&self.period.to_le_bytes());
        bytes[12..].copy_from_slice(&self.image_size.to_le_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8; 16]) -> Option<Self> {
        let (magic, fields) = bytes.split_at(8);
        if magic != MAGIC {
            return None;
        }
        let (period, size) = fields.split_at(4);
        Self::new(
            u32::from_le_bytes(period.try_into().ok()?).into(),
            u32::from_le_bytes(size.try_into().ok()?).into(),
        )
    }
}

const _: () = assert!(core::mem::size_of::<Launch>() == 8);

#[cfg(test)]
mod tests;
