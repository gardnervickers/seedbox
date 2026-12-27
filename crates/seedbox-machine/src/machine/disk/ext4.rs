//! The static metadata of an ext4 filesystem on a store, as `disk_error`'s
//! `data` scope spares it: what `mke2fs` lays out at format time and never
//! moves. That is the boot block and superblocks, group descriptor tables
//! and their reserved growth, block and inode bitmaps, inode tables, and the
//! blocks of the reserved inodes (the journal among them) and the orphan
//! file. Metadata ext4 allocates later (directories, extent-index and xattr
//! blocks) lies among data blocks; the host keeps no live filesystem model,
//! so it is data here.
//!
//! The layout is a pure function of the store's current bytes, read when a
//! request needs it, so restores and replays see the same answer.
use super::{Store, SECTOR};

/// Static metadata as merged, sorted sector ranges `[start, end)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub ranges: Vec<(u64, u64)>,
}

impl Layout {
    /// Whether any of `sectors` sectors from `sector` is static metadata.
    pub fn overlaps(&self, sector: u64, sectors: u64) -> bool {
        let end = sector.saturating_add(sectors.max(1));
        self.ranges.iter().any(|&(s, e)| sector < e && s < end)
    }
}

/// Read `buffer.len()` bytes at byte `offset`; false past the end.
fn read_at(store: &Store, offset: u64, buffer: &mut [u8]) -> bool {
    let first = offset / SECTOR as u64;
    let skip = (offset % SECTOR as u64) as usize;
    let Some(end) = skip.checked_add(buffer.len()) else {
        return false;
    };
    let sectors = end.div_ceil(SECTOR);
    let Some(total) = sectors.checked_mul(SECTOR) else {
        return false;
    };
    let mut bytes = vec![0; total];
    if store.read(first, &mut bytes).is_err() {
        return false;
    }
    buffer.copy_from_slice(&bytes[skip..end]);
    true
}

/// The static metadata of the store's ext4 filesystem, or `None` when it
/// holds none this reader understands (including before it is formatted).
pub fn layout(store: &Store) -> Option<Layout> {
    let mut read = |offset: u64, buffer: &mut [u8]| read_at(store, offset, buffer);
    let mut sb = [0u8; 1024];
    if !read(1024, &mut sb) || le16(&sb, 56) != 0xef53 {
        return None;
    }
    let log = le32(&sb, 24);
    if log > 6 {
        return None;
    }
    let block = 1024u64 << log;
    let sectors = block / SECTOR as u64;
    let store_blocks = store.capacity() / sectors;
    let incompat = le32(&sb, 96);
    let ro_compat = le32(&sb, 100);
    let wide = incompat & 0x80 != 0;
    // META_BG lays descriptors out per metagroup; the guest formatter does
    // not use it, so such a filesystem is not understood.
    if incompat & 0x10 != 0 {
        return None;
    }
    let hi = |lo: u64, at: usize| lo | if wide { le32(&sb, at) << 32 } else { 0 };
    let blocks = hi(le32(&sb, 4), 0x150);
    let first = le32(&sb, 20);
    let per_group = le32(&sb, 32);
    let inodes_per_group = le32(&sb, 40);
    let dynamic = le32(&sb, 76) >= 1;
    let inode_size = if dynamic { le16(&sb, 88) } else { 128 };
    let desc = if wide { le16(&sb, 254) } else { 32 };
    if per_group == 0
        || inodes_per_group == 0
        || inode_size < 128
        || inode_size > block
        || (wide && (desc < 44 || desc > block))
        || blocks <= first
        || blocks > store_blocks
    {
        return None;
    }
    let groups = (blocks - first).div_ceil(per_group);
    if groups > 1 << 24 {
        return None;
    }
    let table_blocks = inodes_per_group.checked_mul(inode_size)?.div_ceil(block);
    let gdt_blocks = groups.checked_mul(desc)?.div_ceil(block);
    let reserved = le16(&sb, 0xce);
    let sparse = ro_compat & 0x1 != 0;
    let first_gdt = first.checked_add(1)?;
    if first_gdt.checked_add(gdt_blocks)? > blocks {
        return None;
    }
    let gdt_offset = first_gdt.checked_mul(block)?;
    let mut ranges: Vec<(u64, u64)> = vec![(0, first_gdt)];
    let mut tables = Vec::with_capacity(usize::try_from(groups.min(4096)).unwrap_or(0));
    let mut descriptor = vec![0u8; desc as usize];
    for group in 0..groups {
        let start = first.checked_add(group.checked_mul(per_group)?)?;
        if !sparse || has_backup(group) {
            let backup_end = start
                .checked_add(1)?
                .checked_add(gdt_blocks)?
                .checked_add(reserved)?;
            ranges.push((start, backup_end));
        }
        let desc_offset = gdt_offset.checked_add(group.checked_mul(desc)?)?;
        if !read(desc_offset, &mut descriptor) {
            return None;
        }
        let field = |lo: usize, hi: usize| {
            le32(&descriptor, lo) | if wide { le32(&descriptor, hi) << 32 } else { 0 }
        };
        let (block_bitmap, inode_bitmap, table) = (field(0, 0x20), field(4, 0x24), field(8, 0x28));
        let block_bitmap_end = block_bitmap.checked_add(1)?;
        let inode_bitmap_end = inode_bitmap.checked_add(1)?;
        let table_end = table.checked_add(table_blocks)?;
        if block_bitmap_end > blocks || inode_bitmap_end > blocks || table_end > blocks {
            return None;
        }
        ranges.push((block_bitmap, block_bitmap_end));
        ranges.push((inode_bitmap, inode_bitmap_end));
        ranges.push((table, table_end));
        tables.push(table);
    }
    // Reserved inodes below the first ordinary one (the journal, root and
    // lost+found among them) and the orphan file. Those mapped without
    // extents (the resize inode) point into the reserved GDT.
    let first_ino = if dynamic { le32(&sb, 0x54) } else { 11 };
    let journal = le32(&sb, 0xe0);
    if le32(&sb, 92) & 0x4 != 0 && journal == 0 {
        return None;
    }
    let mut inodes: Vec<u64> = (1..=first_ino.clamp(11, 64)).collect();
    if le32(&sb, 92) & 0x1000 != 0 {
        inodes.push(le32(&sb, 0x280));
    }
    for number in inodes.into_iter().filter(|n| *n != 0) {
        let index = number - 1;
        let group_index = usize::try_from(index / inodes_per_group).ok()?;
        let Some(&table) = tables.get(group_index) else {
            continue;
        };
        let mut inode = vec![0u8; inode_size as usize];
        let inode_offset = table
            .checked_mul(block)?
            .checked_add((index % inodes_per_group).checked_mul(inode_size)?)?;
        if !read(inode_offset, &mut inode) {
            return None;
        }
        if le32(&inode, 0x20) & 0x80000 != 0 && le16(&inode, 0x28) == 0xf30a {
            extents(
                &mut read,
                block,
                blocks,
                &inode[0x28..0x28 + 60],
                0,
                &mut ranges,
            )?;
        } else if number == journal {
            return None;
        } else {
            for i in 0..15 {
                let pointer = le32(&inode, 0x28 + i * 4);
                if pointer != 0 && pointer < blocks {
                    ranges.push((pointer, pointer.checked_add(1)?));
                }
            }
        }
    }
    ranges.retain(|(start, end)| end > start);
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in ranges {
        let (start, end) = (start.checked_mul(sectors)?, end.checked_mul(sectors)?);
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    Some(Layout { ranges: merged })
}

/// Whether a group holds a superblock backup under sparse_super: groups 0
/// and 1 and powers of 3, 5 and 7.
fn has_backup(group: u64) -> bool {
    if group <= 1 {
        return true;
    }
    [3u64, 5, 7].iter().any(|&base| {
        let mut n = base;
        while n < group {
            let Some(next) = n.checked_mul(base) else {
                return false;
            };
            n = next;
        }
        n == group
    })
}

/// Add an extent node's blocks and, below the inode, the index nodes.
fn extents(
    read: &mut impl FnMut(u64, &mut [u8]) -> bool,
    block: u64,
    blocks: u64,
    node: &[u8],
    level: u32,
    ranges: &mut Vec<(u64, u64)>,
) -> Option<()> {
    if level > 5 || node.len() < 12 || le16(node, 0) != 0xf30a {
        return None;
    }
    let entries = le16(node, 2) as usize;
    let depth = le16(node, 6);
    let used = entries.checked_mul(12)?.checked_add(12)?;
    if used > node.len() {
        return None;
    }
    for i in 0..entries {
        let entry = &node[12 + i * 12..24 + i * 12];
        if depth == 0 {
            let len = le16(entry, 4);
            let len = if len > 32768 { len - 32768 } else { len };
            let start = le32(entry, 8) | le16(entry, 6) << 32;
            let end = start.checked_add(len)?;
            if end > blocks {
                return None;
            }
            ranges.push((start, end));
        } else {
            let child = le32(entry, 4) | le16(entry, 8) << 32;
            let child_end = child.checked_add(1)?;
            if child_end > blocks {
                return None;
            }
            ranges.push((child, child_end));
            let mut buf = vec![0u8; block as usize];
            if !read(child.checked_mul(block)?, &mut buf) {
                return None;
            }
            extents(read, block, blocks, &buf, level + 1, ranges)?;
        }
    }
    Some(())
}

fn le16(b: &[u8], at: usize) -> u64 {
    u64::from(u16::from_le_bytes([b[at], b[at + 1]]))
}

fn le32(b: &[u8], at: usize) -> u64 {
    u64::from(u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]))
}

#[cfg(test)]
pub(crate) mod fixture {
    pub(crate) fn put16(b: &mut [u8], at: usize, v: u16) {
        b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }
    pub(crate) fn put32(b: &mut [u8], at: usize, v: u32) {
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// Two 4 KiB-block groups of 32768 blocks with flex_bg-style tables
    /// packed in group 0, and a journal inode with one extent, in a 41 KiB
    /// prefix; the rest of the 256 MiB filesystem reads as zeros.
    pub(crate) fn image() -> Vec<u8> {
        let block = 4096usize;
        let mut disk = vec![0u8; 41 * block];
        let sb = &mut disk[1024..2048];
        put32(sb, 4, 65536); // blocks
        put32(sb, 20, 0); // first data block
        put32(sb, 24, 2); // 4 KiB blocks
        put32(sb, 32, 32768); // blocks per group
        put32(sb, 40, 256); // inodes per group
        put16(sb, 56, 0xef53);
        put32(sb, 76, 1); // dynamic revision
        put16(sb, 88, 256); // inode size
        put32(sb, 92, 0x4); // has_journal
        put32(sb, 100, 0x1); // sparse_super
        put16(sb, 0xce, 3); // reserved GDT blocks
        put32(sb, 0xe0, 8); // journal inode
                            // Group descriptors at block 1: bitmaps at 5, 6 and 7, 8; inode
                            // tables at 9 and 25 (16 blocks each: 256 inodes of 256 bytes).
        for (g, (bb, ib, it)) in [(5u32, 7u32, 9u32), (6, 8, 25)].iter().enumerate() {
            let d = &mut disk[block + g * 32..block + g * 32 + 32];
            put32(d, 0, *bb);
            put32(d, 4, *ib);
            put32(d, 8, *it);
        }
        // Journal inode 8: index 7 in group 0's table at block 9.
        let inode = &mut disk[9 * block + 7 * 256..9 * block + 8 * 256];
        put32(inode, 0x20, 0x80000);
        let node = &mut inode[0x28..0x28 + 60];
        put16(node, 0, 0xf30a);
        put16(node, 2, 1);
        put16(node, 6, 0);
        put32(&mut node[12..24], 0, 0);
        put16(&mut node[12..24], 4, 1024);
        put32(&mut node[12..24], 8, 40_000);
        disk
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::*;
    use super::*;

    fn store(prefix: &[u8], sectors: u64) -> Store {
        let mut store = Store::zeroed(sectors).unwrap();
        store.write(0, prefix).unwrap();
        store
    }

    #[test]
    fn static_metadata_covers_superblocks_tables_and_the_journal() {
        let store = store(&image(), 65536 * 8);
        let ranges = layout(&store).unwrap().ranges;
        let s = |block: u64| block * 8;
        assert_eq!(
            ranges,
            vec![
                // Superblock, descriptors, reserved GDT, then the packed
                // bitmaps and both inode tables: blocks 0..41.
                (0, s(41)),
                // Group 1's backup superblock, descriptor and reserved GDT.
                (s(32768), s(32768 + 5)),
                // The journal.
                (s(40_000), s(41_024)),
            ]
        );
        let layout = layout(&store).unwrap();
        assert!(layout.overlaps(s(40), 8));
        assert!(!layout.overlaps(s(41), 8));
        assert!(layout.overlaps(s(41) - 1, 2));
        assert!(!layout.overlaps(s(50_000), 8));
    }

    #[test]
    fn a_store_without_ext4_has_no_layout() {
        assert_eq!(layout(&Store::zeroed(64).unwrap()), None);
        let mut disk = image();
        put32(&mut disk[1024..2048], 96, 0x10); // meta_bg
        assert_eq!(layout(&store(&disk, 65536 * 8)), None);
        // A superblock past the end of a tiny store is no filesystem.
        assert_eq!(layout(&Store::zeroed(2).unwrap()), None);
    }

    #[test]
    fn sparse_superblock_backups() {
        let groups: Vec<u64> = (0..60).filter(|g| has_backup(*g)).collect();
        assert_eq!(groups, [0, 1, 3, 5, 7, 9, 25, 27, 49]);
    }

    #[test]
    fn wide_64bit_descriptor_size_bounds_and_valid_64bit_image() {
        // 64bit incompat flag (0x80) with s_desc_size < 44 (0, 32, 43) or > block
        // must return None instead of indexing past the descriptor buffer.
        for bad_desc_size in [0u16, 16, 32, 43, 4097] {
            let mut disk = image();
            let sb = &mut disk[1024..2048];
            put32(sb, 96, 0x80); // EXT4_FEATURE_INCOMPAT_64BIT
            put16(sb, 254, bad_desc_size);
            assert_eq!(
                layout(&store(&disk, 65536 * 8)),
                None,
                "s_desc_size={bad_desc_size}"
            );
        }

        // A valid 64-bit ext4 layout with 64-byte descriptors still parses cleanly.
        let block = 4096usize;
        let mut disk = image();
        let sb = &mut disk[1024..2048];
        put32(sb, 96, 0x80);
        put16(sb, 254, 64);
        // Rewrite the two group descriptors at 64-byte stride.
        disk[block..block + 128].fill(0);
        for (g, (bb, ib, it)) in [(5u32, 7u32, 9u32), (6, 8, 25)].iter().enumerate() {
            let d = &mut disk[block + g * 64..block + g * 64 + 64];
            put32(d, 0, *bb);
            put32(d, 4, *ib);
            put32(d, 8, *it);
        }
        let s = |b: u64| b * 8;
        let ranges = layout(&store(&disk, 65536 * 8)).unwrap().ranges;
        assert_eq!(
            ranges,
            vec![(0, s(41)), (s(32768), s(32768 + 5)), (s(40_000), s(41_024)),]
        );
    }

    #[test]
    fn malformed_superblock_and_descriptors_never_overflow_or_panic() {
        let block = 4096usize;
        let sectors = 65536 * 8;

        // Huge bg_inode_table_hi in a 64-bit descriptor would overflow `table * block`
        // and `table + table_blocks` without checked arithmetic.
        {
            let mut disk = image();
            put32(&mut disk[1024..2048], 96, 0x80);
            put16(&mut disk[1024..2048], 254, 64);
            disk[block..block + 128].fill(0);
            put32(&mut disk[block..block + 64], 0, 5);
            put32(&mut disk[block..block + 64], 4, 7);
            put32(&mut disk[block..block + 64], 8, u32::MAX);
            put32(&mut disk[block..block + 64], 0x28, u32::MAX); // bg_inode_table_hi
            assert_eq!(layout(&store(&disk, sectors)), None);
        }

        // Huge bg_block_bitmap_hi would overflow `block_bitmap + 1`.
        {
            let mut disk = image();
            put32(&mut disk[1024..2048], 96, 0x80);
            put16(&mut disk[1024..2048], 254, 64);
            disk[block..block + 128].fill(0);
            put32(&mut disk[block..block + 64], 0, u32::MAX);
            put32(&mut disk[block..block + 64], 0x20, u32::MAX); // bg_block_bitmap_hi
            assert_eq!(layout(&store(&disk, sectors)), None);
        }

        // Huge s_blocks_count_hi claiming more blocks than the store holds.
        {
            let mut disk = image();
            put32(&mut disk[1024..2048], 96, 0x80);
            put16(&mut disk[1024..2048], 254, 64);
            put32(&mut disk[1024..2048], 0x150, u32::MAX);
            assert_eq!(layout(&store(&disk, sectors)), None);
        }

        // Huge s_first_data_block would overflow `(first + 1) * block`.
        {
            let mut disk = image();
            put32(&mut disk[1024..2048], 20, u32::MAX);
            assert_eq!(layout(&store(&disk, sectors)), None);
        }

        // Huge extent child block at depth 1 would overflow `child * block`.
        {
            let mut disk = image();
            let node = &mut disk[9 * block + 7 * 256 + 0x28..9 * block + 7 * 256 + 0x28 + 60];
            put16(node, 6, 1); // depth = 1 (internal index node)
            put32(&mut node[12..24], 4, u32::MAX); // child_lo
            put16(&mut node[12..24], 8, u16::MAX); // child_hi
            assert_eq!(layout(&store(&disk, sectors)), None);
        }

        // Extent leaf pointing past filesystem bounds.
        {
            let mut disk = image();
            let node = &mut disk[9 * block + 7 * 256 + 0x28..9 * block + 7 * 256 + 0x28 + 60];
            put16(&mut node[12..24], 6, u16::MAX); // ee_start_hi
            put32(&mut node[12..24], 8, u32::MAX); // ee_start_lo
            assert_eq!(layout(&store(&disk, sectors)), None);
        }
    }
}
