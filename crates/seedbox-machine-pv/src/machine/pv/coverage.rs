//! Which application code a guest ran, as the ARM64 translator reports it: one
//! hypercall for each block it publishes. The worker answers these before any
//! device, clock or witness sees the exit, and keeps what they say out of its
//! state, so recording moves nothing in a run. Only guest RAM shows it.
use seedbox_machine::machine::{BlockCoverage, CoverageBlock, CoverageModule};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// The guest asks once per boot whether anything records coverage, and
/// reports nothing unless the answer is 1. The function numbers, in SMCCC's
/// range for a hypervisor's own services, match `sb_text.c`.
#[cfg(target_arch = "aarch64")]
pub(super) const QUERY: u64 = 0x8600_5b00;
#[cfg(target_arch = "aarch64")]
pub(super) const BLOCK: u64 = QUERY + 1;
#[cfg(target_arch = "aarch64")]
pub(super) const MODULE: u64 = QUERY + 2;

/// Mappings that have no file, whose blocks name no module of their own.
const VDSO: u64 = 1;
const ANONYMOUS: u64 = 2;

/// The worker's side: what the guest reported since it was last asked.
#[derive(Default)]
pub(super) struct Collector {
    /// The answer to [`QUERY`].
    pub(super) recording: bool,
    modules: BTreeMap<u64, CoverageModule>,
    blocks: BTreeMap<(u64, u64), CoverageBlock>,
}

impl Collector {
    #[cfg(any(test, target_arch = "aarch64"))]
    pub(super) fn module(&mut self, hash: u64, flags: u32, name: String) {
        self.modules
            .entry(hash)
            .or_insert_with(|| module(hash, flags as u8, name));
    }
    /// Keep the first report of a block: a cache reset publishes it again.
    #[cfg(any(test, target_arch = "aarch64"))]
    pub(super) fn block(&mut self, block: CoverageBlock) {
        self.blocks
            .entry((block.module_hash, block.file_offset))
            .or_insert(block);
    }
    /// A rewind leaves the run that these blocks came from. The guest names a
    /// file again only when it looks the mapping up again, so keep the names.
    pub(super) fn rewind(&mut self) {
        self.blocks.clear();
    }
    pub(super) fn take(&mut self) -> BlockCoverage {
        let blocks: Vec<_> = std::mem::take(&mut self.blocks).into_values().collect();
        let used: BTreeSet<u64> = blocks.iter().map(|block| block.module_hash).collect();
        let modules = used
            .into_iter()
            .filter_map(|hash| match hash {
                VDSO => Some(module(hash, 2, "[vdso]".into())),
                ANONYMOUS => Some(module(hash, 0, "[anon]".into())),
                _ => self.modules.get(&hash).cloned(),
            })
            .collect();
        BlockCoverage { modules, blocks }
    }
}

fn module(hash: u64, flags: u8, name: String) -> CoverageModule {
    CoverageModule {
        hash,
        name,
        exec_file: flags & 1 != 0,
        vdso: flags & 2 != 0,
        boot_file: flags & 4 != 0,
    }
}

/// Write `coverage` for the client. A large binary's blocks are more than a
/// protocol message holds, so they go through a file.
pub(super) fn write(path: &Path, coverage: &BlockCoverage) -> Result<(), String> {
    std::fs::write(path, encode(coverage))
        .map_err(|e| format!("PV coverage write {}: {e}", path.display()))
}

pub(super) fn read(path: &Path) -> Result<BlockCoverage, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("PV coverage read {}: {e}", path.display()))?;
    decode(&bytes).ok_or_else(|| format!("PV coverage file {} is malformed", path.display()))
}

/// A count and the modules, then a count and the blocks, little-endian.
fn encode(coverage: &BlockCoverage) -> Vec<u8> {
    let BlockCoverage { modules, blocks } = coverage;
    let mut out = Vec::with_capacity(8 + modules.len() * 32 + blocks.len() * 30);
    out.extend_from_slice(&(modules.len() as u32).to_le_bytes());
    for module in modules {
        let CoverageModule {
            hash,
            name,
            exec_file,
            vdso,
            boot_file,
        } = module;
        out.extend_from_slice(&hash.to_le_bytes());
        out.push(u8::from(*exec_file) | u8::from(*vdso) << 1 | u8::from(*boot_file) << 2);
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
    }
    out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
    for block in blocks {
        let CoverageBlock {
            module_hash,
            file_offset,
            flags,
            count,
            at_ns,
        } = block;
        out.extend_from_slice(&module_hash.to_le_bytes());
        out.extend_from_slice(&file_offset.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&at_ns.to_le_bytes());
    }
    out
}

/// The inverse of [`encode`]; `None` unless it accounts for every byte.
fn decode(mut bytes: &[u8]) -> Option<BlockCoverage> {
    fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
        let (head, tail) = bytes.split_first_chunk()?;
        *bytes = tail;
        Some(*head)
    }
    let bytes = &mut bytes;
    let mut modules = Vec::new();
    for _ in 0..u32::from_le_bytes(take(bytes)?) {
        let hash = u64::from_le_bytes(take(bytes)?);
        let [flags] = take(bytes)?;
        let length = u32::from_le_bytes(take(bytes)?) as usize;
        let (name, tail) = bytes.split_at_checked(length)?;
        *bytes = tail;
        modules.push(module(hash, flags, String::from_utf8(name.into()).ok()?));
    }
    let mut blocks = Vec::new();
    for _ in 0..u32::from_le_bytes(take(bytes)?) {
        blocks.push(CoverageBlock {
            module_hash: u64::from_le_bytes(take(bytes)?),
            file_offset: u64::from_le_bytes(take(bytes)?),
            flags: u32::from_le_bytes(take(bytes)?),
            count: u16::from_le_bytes(take(bytes)?),
            at_ns: u64::from_le_bytes(take(bytes)?),
        });
    }
    bytes
        .is_empty()
        .then_some(BlockCoverage { modules, blocks })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(module_hash: u64, file_offset: u64, at_ns: u64) -> CoverageBlock {
        CoverageBlock {
            module_hash,
            file_offset,
            flags: u32::from(module_hash > ANONYMOUS),
            count: 4,
            at_ns,
        }
    }

    #[test]
    fn a_batch_holds_each_block_once_with_the_modules_it_names() {
        let mut collector = Collector::default();
        collector.module(0x1234, 1, "app".into());
        collector.module(0x5678, 1, "unused".into());
        for reported in [
            block(0x1234, 0x100, 5),
            block(0x1234, 0x100, 9),
            block(VDSO, 0x40, 6),
            block(ANONYMOUS, 0x80, 7),
        ] {
            collector.block(reported);
        }
        let batch = collector.take();
        assert_eq!(
            batch.blocks,
            [
                block(VDSO, 0x40, 6),
                block(ANONYMOUS, 0x80, 7),
                block(0x1234, 0x100, 5)
            ]
        );
        let names: Vec<_> = batch.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["[vdso]", "[anon]", "app"]);
        assert_eq!(collector.take(), BlockCoverage::default());
    }

    #[test]
    fn a_rewind_drops_blocks_and_keeps_module_names() {
        let mut collector = Collector::default();
        collector.module(0x1234, 1, "app".into());
        collector.block(block(0x1234, 0x200, 1));
        collector.rewind();
        assert_eq!(collector.take(), BlockCoverage::default());
        collector.block(block(0x1234, 0x300, 2));
        let batch = collector.take();
        assert_eq!(batch.blocks, [block(0x1234, 0x300, 2)]);
        assert_eq!(batch.modules[0].name, "app");
    }

    #[test]
    fn a_batch_survives_the_file_and_a_damaged_one_is_refused() {
        let mut collector = Collector::default();
        collector.module(0x1234, 5, "app-é".into());
        collector.block(block(0x1234, u64::MAX, u64::MAX));
        collector.block(block(VDSO, 0, 0));
        let batch = collector.take();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("blocks");
        write(&path, &batch).unwrap();
        assert_eq!(read(&path).unwrap(), batch);
        assert_eq!(
            decode(&encode(&BlockCoverage::default())),
            Some(BlockCoverage::default())
        );
        let bytes = encode(&batch);
        for length in 0..bytes.len() {
            assert_eq!(decode(&bytes[..length]), None, "{length} bytes");
        }
        assert_eq!(decode(&[bytes, vec![0]].concat()), None);
    }
}
