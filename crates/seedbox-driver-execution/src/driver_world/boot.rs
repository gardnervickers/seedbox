//! Complete boot authority and its derived logical filesystem view. Import does
//! not extract guest paths on the host or alter the complete bytes being launched.
#[cfg(test)]
mod tests;
use crate::{
    store::{ContentDigest, ContentStore},
    Error, Result,
};
use seedbox_engine_protocol::driver_world::{self as wire, Artifact};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::Path,
};

fn bad(message: impl Into<String>) -> Error {
    Error::Integrity(message.into())
}
pub(super) fn complete(bytes: &[u8]) -> bool {
    bytes.starts_with(b"070701") || bytes.starts_with(b"070702")
}
/// The first bytes of a segment manifest, the object a prepared machine's
/// `bootArchive` names. JSON follows.
const SEGMENTS: &[u8; 8] = b"SBXBSEG1";
const MANIFEST_LIMIT: u64 = 64 * 1024;
/// Whether these leading bytes start a segment manifest.
pub(super) fn segmented(prefix: &[u8]) -> bool {
    prefix.starts_with(SEGMENTS)
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    composed: wire::Composed,
    segments: Vec<wire::Composed>,
}
/// Store each segment of a boot archive and a manifest naming them in order,
/// with the digest and length of their concatenation. Returns the manifest's
/// digest. Segments shared by machines are one object.
pub(crate) fn put_segments(store: &ContentStore, parts: &[&[u8]]) -> Result<ContentDigest> {
    let mut composed = sha2::Sha256::new();
    let mut segments = Vec::with_capacity(parts.len());
    for part in parts {
        composed.update(part);
        segments.push(wire::Composed {
            sha256: store.put(part)?.hex().into(),
            length: part.len() as u64,
        });
    }
    let manifest = Manifest {
        composed: wire::Composed {
            sha256: ContentDigest::finish(composed).hex().into(),
            length: parts.iter().map(|part| part.len() as u64).sum(),
        },
        segments,
    };
    let mut bytes = SEGMENTS.to_vec();
    serde_json::to_writer(&mut bytes, &manifest)?;
    store.put(&bytes)
}
/// The boot archive `manifest` names: the segments it lists, each referring
/// to its stored object (`asset:`), and their composed identity.
pub(super) fn archive(manifest: Artifact, bytes: &[u8]) -> Result<wire::BootArchive> {
    let body = bytes
        .strip_prefix(SEGMENTS.as_slice())
        .filter(|_| bytes.len() as u64 <= MANIFEST_LIMIT)
        .ok_or_else(|| bad("invalid boot segment manifest"))?;
    let Manifest { composed, segments } = serde_json::from_slice(body)?;
    let archive = wire::BootArchive {
        manifest,
        segments: segments
            .into_iter()
            .map(|segment| Artifact {
                artifact: format!("asset:{}", segment.sha256),
                sha256: segment.sha256,
                length: segment.length,
            })
            .collect(),
        composed,
    };
    archive.validate().map_err(bad)?;
    Ok(archive)
}
/// The boot archive a stored `bootArchive` object names: a segment manifest,
/// or a complete archive supplied whole, which is its own only segment.
pub(crate) fn stored(store: &ContentStore, digest: &ContentDigest) -> Result<wire::BootArchive> {
    let length = store.size(digest)?;
    let object = Artifact {
        sha256: digest.hex().into(),
        length,
        artifact: format!("asset:{}", digest.hex()),
    };
    let prefix = store.read_prefix(digest, SEGMENTS.len() as u64)?;
    if complete(&prefix) {
        return Ok(wire::BootArchive::whole(object));
    }
    if !segmented(&prefix) || length > MANIFEST_LIMIT {
        return Err(bad("boot archive is neither newc nor a segment manifest"));
    }
    archive(object, &store.read(digest)?)
}
/// Read a materialized manifest file, bounded.
pub(super) fn read_manifest(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MANIFEST_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}
/// The bytes a machine boots: its segments read in order straight into one
/// buffer, each file checked for its length. The composed length is checked;
/// the digests are the segments' own, checked when they were stored or
/// materialized. The composed SHA-256 is informational and not hashed here:
/// the per-segment digests and the total length already fix the bytes.
pub(super) fn compose(boot: &wire::BootArchive) -> Result<Vec<u8>> {
    let length = usize::try_from(boot.composed.length)
        .map_err(|_| bad("boot archive exceeds host memory range"))?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| bad("boot archive allocation failed"))?;
    bytes.resize(length, 0);
    let mut at = 0usize;
    for segment in &boot.segments {
        let end = usize::try_from(segment.length)
            .ok()
            .and_then(|length| at.checked_add(length))
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| bad("boot archive segments differ from their composed length"))?;
        super::build::open_input(segment)?.read_exact(&mut bytes[at..end])?;
        at = end;
    }
    if at != length {
        return Err(bad(
            "boot archive segments differ from their composed length",
        ));
    }
    Ok(bytes)
}
pub(super) fn minimum_memory(archive_len: u64) -> Result<u64> {
    archive_len
        .checked_mul(3)
        .and_then(|bytes| bytes.checked_add(128 * 1024 * 1024))
        .ok_or_else(|| bad("complete boot RAM sizing overflow"))
}
#[derive(Clone)]
struct Node {
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: u32,
    dev: (u32, u32),
    data: Vec<u8>,
    inode: Option<(u64, u32, u32, u32)>,
}
fn take<'a>(bytes: &'a [u8], cursor: &mut usize, count: usize) -> Result<&'a [u8]> {
    let end = cursor
        .checked_add(count)
        .ok_or_else(|| bad("newc offset overflow"))?;
    let value = bytes
        .get(*cursor..end)
        .ok_or_else(|| bad("truncated complete newc boot archive"))?;
    *cursor = end;
    Ok(value)
}
fn align(bytes: &[u8], cursor: &mut usize) -> Result<()> {
    let n = (4 - (*cursor % 4)) % 4;
    take(bytes, cursor, n)?;
    Ok(())
}
pub(super) fn filesystem(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut cursor = 0;
    let mut archive = 0u64;
    let mut nodes = BTreeMap::new();
    let mut links = BTreeMap::new();
    while cursor < bytes.len() {
        while bytes.get(cursor) == Some(&0) {
            cursor += 1;
        }
        if cursor == bytes.len() {
            break;
        }
        let header = take(bytes, &mut cursor, 110)?;
        let crc = match &header[..6] {
            b"070701" => false,
            b"070702" => true,
            _ => return Err(bad("complete boot must be an uncompressed newc archive")),
        };
        let field = |index: usize| -> Result<u32> {
            let begin = 6 + index * 8;
            u32::from_str_radix(
                std::str::from_utf8(&header[begin..begin + 8])
                    .map_err(|_| bad("invalid newc hexadecimal field"))?,
                16,
            )
            .map_err(|_| bad("invalid newc hexadecimal field"))
        };
        let size = field(6)? as usize;
        let name_len = field(11)? as usize;
        let name = take(bytes, &mut cursor, name_len)?;
        // Linux requires the field's last byte to be NUL and reads the name
        // as a C string: a page-aligned file's name is padded with NULs.
        if name.last() != Some(&0) {
            return Err(bad("invalid complete boot newc path"));
        }
        let name = &name[..name.iter().position(|b| *b == 0).unwrap_or_default()];
        if name.is_empty() {
            return Err(bad("invalid complete boot newc path"));
        }
        align(bytes, &mut cursor)?;
        let data = take(bytes, &mut cursor, size)?;
        align(bytes, &mut cursor)?;
        if crc
            && data
                .iter()
                .fold(0u32, |sum, b| sum.wrapping_add(u32::from(*b)))
                != field(12)?
        {
            return Err(bad("complete boot newc checksum mismatch"));
        }
        if name == b"TRAILER!!!" {
            archive = archive
                .checked_add(1)
                .ok_or_else(|| bad("newc archive count overflow"))?;
            continue;
        }
        let mode = field(1)?;
        let inode = (mode & 0o170000 == 0o100000 && field(4)? > 1).then_some((
            archive,
            field(7)?,
            field(8)?,
            field(0)?,
        ));
        if let Some(key) = inode {
            if !data.is_empty() || !links.contains_key(&key) {
                links.insert(key, data.to_vec());
            }
        }
        nodes.insert(
            name.to_vec(),
            Node {
                mode,
                uid: field(2)?,
                gid: field(3)?,
                mtime: field(5)?,
                dev: (field(9)?, field(10)?),
                data: data.to_vec(),
                inode,
            },
        );
    }
    let mut tar = tar::Builder::new(Vec::new());
    let mut targets = BTreeMap::<(u64, u32, u32, u32), Vec<u8>>::new();
    for (name, node) in nodes {
        let mut header = tar::Header::new_gnu();
        header.set_mode(node.mode & 0o7777);
        header.set_uid(u64::from(node.uid));
        header.set_gid(u64::from(node.gid));
        header.set_mtime(u64::from(node.mtime));
        let data = node
            .inode
            .and_then(|key| links.get(&key))
            .unwrap_or(&node.data);
        let kind = match node.mode & 0o170000 {
            0o100000 => tar::EntryType::Regular,
            0o040000 => tar::EntryType::Directory,
            0o120000 => tar::EntryType::Symlink,
            0o020000 => tar::EntryType::Char,
            0o060000 => tar::EntryType::Block,
            0o010000 => tar::EntryType::Fifo,
            _ => return Err(bad("unsupported Linux file type in complete boot")),
        };
        header.set_entry_type(kind);
        header.set_size(if kind.is_file() { data.len() as u64 } else { 0 });
        let path = std::ffi::OsStr::from_bytes(&name);
        if let Some(key) = node.inode {
            if let Some(target) = targets.get(&key) {
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                tar.append_link(&mut header, path, std::ffi::OsStr::from_bytes(target))?;
                continue;
            }
            targets.insert(key, name.clone());
        }
        if kind.is_symlink() {
            tar.append_link(&mut header, path, std::ffi::OsStr::from_bytes(data))?;
        } else {
            if kind.is_character_special() || kind.is_block_special() {
                header.set_device_major(node.dev.0)?;
                header.set_device_minor(node.dev.1)?;
            }
            tar.append_data(
                &mut header,
                path,
                if kind.is_file() { data.as_slice() } else { &[] },
            )?;
        }
    }
    Ok(tar.into_inner()?)
}
pub(super) fn retain_view(bytes: &[u8], output: &Path) -> Result<Artifact> {
    fs::create_dir_all(output)?;
    let data = filesystem(bytes)?;
    let mut file = tempfile::Builder::new()
        .prefix("driver-boot-view-")
        .suffix(".tar")
        .tempfile_in(output)?;
    file.write_all(&data)?;
    file.as_file().sync_all()?;
    let (_, path) = file.keep().map_err(|error| {
        bad(format!(
            "retain complete boot filesystem view: {}",
            error.error
        ))
    })?;
    Ok(Artifact {
        sha256: crate::store::ContentDigest::of(&data).hex().into(),
        length: data.len() as u64,
        artifact: path
            .to_str()
            .ok_or_else(|| bad("boot view path is not UTF-8"))?
            .into(),
    })
}
