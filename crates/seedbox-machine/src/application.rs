//! Shared archive preparation. Linux paths remain archive bytes; guest files
//! are never extracted on the host. Backend derivation does not mutate inputs.
use crate::definition::{DefinitionError, FilesystemArchive, Launch, PreparedApplication};
mod environment;
pub use environment::{GuestEnvironment, GuestLimits, NamedVolume};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
};
/// Kernel image and its complete caller-supplied argument string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kernel {
    pub image: Vec<u8>,
    /// Passed verbatim; the backend does not inject or override arguments.
    pub command_line: String,
}
/// Guest bootstrap assets supplied separately from application configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestBootstrap {
    pub kernel: Kernel,
    pub init: Vec<u8>,
    /// Optional base archive, represented by an empty vector when absent.
    pub base_initramfs: Vec<u8>,
    /// Guest CLOCK_REALTIME at boot is this many seconds plus the machine
    /// counter; backend factories receive it from their caller.
    pub epoch_seconds: u32,
}

const RECIPE_MAGIC: &[u8; 8] = b"SBXAPP2\0";
const FIELD_LIMIT: usize = 16 * 1024 * 1024;
const LIST_LIMIT: usize = 65536;
#[derive(Clone)]
enum Kind {
    File(Vec<u8>),
    Directory,
    Symlink(Vec<u8>),
    Hardlink(Vec<u8>),
    Character(u32, u32),
    Block(u32, u32),
    Fifo,
}
#[derive(Clone)]
struct Node {
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: u32,
    kind: Kind,
}
fn invalid(text: impl Into<String>) -> DefinitionError {
    DefinitionError(text.into())
}
fn narrow(n: u64, what: &str) -> Result<u32, DefinitionError> {
    u32::try_from(n).map_err(|_| invalid(format!("{what} exceeds newc range")))
}
fn path(bytes: &[u8]) -> Result<Vec<u8>, DefinitionError> {
    if bytes.contains(&0) || bytes.starts_with(b"/") {
        return Err(invalid(
            "filesystem path must be relative and contain no NUL",
        ));
    }
    let mut out = vec![];
    for part in bytes.split(|b| *b == b'/') {
        if part.is_empty() || part == b"." {
            continue;
        }
        if part == b".." {
            return Err(invalid("filesystem path escapes its root"));
        }
        if !out.is_empty() {
            out.push(b'/');
        }
        out.extend(part);
    }
    Ok(out)
}
fn directory() -> Node {
    Node {
        mode: 0o40755,
        uid: 0,
        gid: 0,
        mtime: 0,
        kind: Kind::Directory,
    }
}
// tar::Archive allocates GNU long-name/link and local PAX bodies before
// yielding entries. Bound physical extension framing first, without copies.
fn archive_preflight(
    bytes: &[u8],
    limits: crate::definition::ArchiveValidationLimits,
) -> Result<(u64, u64), DefinitionError> {
    let mut offset = 0usize;
    let mut records = 0u64;
    let mut extensions = 0u64;
    let mut metadata = 0u64;
    let mut pax_size = None;
    let mut path_override = false;
    loop {
        if offset >= bytes.len() {
            return Ok((extensions, metadata));
        }
        let header_end = offset
            .checked_add(512)
            .ok_or_else(|| invalid("tar offset overflow"))?;
        let block = bytes
            .get(offset..header_end)
            .ok_or_else(|| invalid("truncated tar header"))?;
        if block.iter().all(|b| *b == 0) {
            return Ok((extensions, metadata));
        }
        records = records
            .checked_add(1)
            .ok_or_else(|| invalid("tar entry count overflow"))?;
        if records > limits.entries {
            return Err(invalid("archive entry validation limit exceeded"));
        }
        let header = tar::Header::from_byte_slice(block);
        let kind = header.entry_type();
        if kind.is_gnu_sparse() {
            return Err(invalid("unsupported filesystem tar entry type"));
        }
        let extension = kind.is_gnu_longname()
            || kind.is_gnu_longlink()
            || kind.is_pax_local_extensions()
            || kind.is_pax_global_extensions();
        let size = if extension {
            header.entry_size()
        } else {
            match pax_size.take() {
                Some(n) => Ok(n),
                None => header.entry_size(),
            }
        }
        .map_err(|e| invalid(format!("filesystem tar size: {e}")))?;
        let data_end = header_end
            .checked_add(usize::try_from(size).map_err(|_| invalid("tar size host range"))?)
            .ok_or_else(|| invalid("tar data offset overflow"))?;
        let data = bytes
            .get(header_end..data_end)
            .ok_or_else(|| invalid("truncated tar data"))?;
        if !extension && !path_override {
            let name = header.as_bytes()[..100]
                .iter()
                .position(|b| *b == 0)
                .unwrap_or(100);
            let prefix = header
                .as_ustar()
                .map(|h| {
                    h.prefix
                        .iter()
                        .position(|b| *b == 0)
                        .unwrap_or(h.prefix.len())
                })
                .unwrap_or(0);
            let length = name + prefix + usize::from(prefix > 0);
            if length as u64 > limits.path_bytes {
                return Err(invalid("archive header path limit exceeded"));
            }
            // Header::path_bytes joins a ustar prefix into a Cow<Vec> before
            // yielding it. Reserve this bounded temporary before tar parses.
            if prefix > 0 {
                metadata = metadata
                    .checked_add(length as u64)
                    .ok_or_else(|| invalid("tar prefix accounting overflow"))?;
            }
            if metadata > limits.metadata_bytes {
                return Err(invalid("archive header metadata limit exceeded"));
            }
        }
        if !extension {
            path_override = false;
        }
        if extension {
            extensions = extensions
                .checked_add(1)
                .ok_or_else(|| invalid("tar extension count overflow"))?;
            metadata = metadata
                .checked_add(size)
                .ok_or_else(|| invalid("tar extension size overflow"))?;
            if metadata > limits.metadata_bytes {
                return Err(invalid("archive extension metadata limit exceeded"));
            }
            if kind.is_gnu_longname() || kind.is_gnu_longlink() {
                let length = data.strip_suffix(&[0]).unwrap_or(data).len() as u64;
                if length > limits.path_bytes {
                    return Err(invalid("archive extension path limit exceeded"));
                }
                if kind.is_gnu_longname() {
                    path_override = true;
                }
            }
            if kind.is_pax_local_extensions()
                && (header.as_gnu().is_some() || header.as_ustar().is_some())
            {
                let mut size_seen = false;
                for attr in tar::PaxExtensions::new(data) {
                    let attr = attr.map_err(|e| invalid(format!("filesystem attributes: {e}")))?;
                    if attr.key_bytes() == b"size" && !size_seen {
                        pax_size = attr.value().ok().and_then(|v| v.parse::<u64>().ok());
                        size_seen = true;
                    }
                    if attr.key_bytes() == b"path" || attr.key_bytes() == b"linkpath" {
                        if attr.value_bytes().len() as u64 > limits.path_bytes {
                            return Err(invalid("archive extension path limit exceeded"));
                        }
                        if attr.key_bytes() == b"path" {
                            path_override = true;
                        }
                    }
                }
            }
        }
        let padded = size
            .checked_add(511)
            .map(|n| n & !511)
            .ok_or_else(|| invalid("tar padding overflow"))?;
        offset = header_end
            .checked_add(usize::try_from(padded).map_err(|_| invalid("tar padding host range"))?)
            .ok_or_else(|| invalid("tar next offset overflow"))?;
    }
}
fn filesystem(bytes: &[u8]) -> Result<BTreeMap<Vec<u8>, Node>, DefinitionError> {
    filesystem_mode(
        bytes,
        true,
        crate::definition::ArchiveValidationLimits::UNLIMITED,
    )
}
fn filesystem_mode(
    bytes: &[u8],
    retain_data: bool,
    limits: crate::definition::ArchiveValidationLimits,
) -> Result<BTreeMap<Vec<u8>, Node>, DefinitionError> {
    let (mut count, extension_bytes) = archive_preflight(bytes, limits)?;
    let limits = crate::definition::ArchiveValidationLimits {
        metadata_bytes: limits
            .metadata_bytes
            .checked_sub(extension_bytes)
            .ok_or_else(|| invalid("archive extension metadata limit exceeded"))?,
        ..limits
    };
    let mut paths = 0u64;
    let mut expanded = 0u64;
    fn budget(total: &mut u64, n: u64, max: u64) -> Result<(), DefinitionError> {
        *total = total
            .checked_add(n)
            .ok_or_else(|| invalid("archive validation accounting overflow"))?;
        if *total > max {
            Err(invalid("archive validation limit exceeded"))
        } else {
            Ok(())
        }
    }
    fn metadata(count: u64, paths: u64, limit: u64) -> Result<(), DefinitionError> {
        let per_entry = (std::mem::size_of::<Node>() + 3 * std::mem::size_of::<Vec<u8>>()) as u64;
        let used = count
            .checked_mul(per_entry)
            .and_then(|n| paths.checked_mul(2).and_then(|p| n.checked_add(p)))
            .ok_or_else(|| invalid("archive metadata accounting overflow"))?;
        if used > limit {
            Err(invalid("archive metadata validation limit exceeded"))
        } else {
            Ok(())
        }
    }
    let entry_limit = limits.entries;
    let mut nodes = BTreeMap::new();
    let mut archive = tar::Archive::new(bytes);
    for entry in archive
        .entries()
        .map_err(|e| invalid(format!("filesystem tar: {e}")))?
    {
        let mut entry = entry.map_err(|e| invalid(format!("filesystem tar entry: {e}")))?;
        budget(&mut count, 1, entry_limit)?;
        metadata(count, paths, limits.metadata_bytes)?;
        budget(
            &mut paths,
            entry.path_bytes().len() as u64,
            limits.path_bytes,
        )?;
        metadata(count, paths, limits.metadata_bytes)?;
        if let Some(attributes) = entry
            .pax_extensions()
            .map_err(|e| invalid(format!("filesystem attributes: {e}")))?
        {
            for attribute in attributes {
                let attribute =
                    attribute.map_err(|e| invalid(format!("filesystem attribute: {e}")))?;
                let key = attribute.key_bytes();
                if key.starts_with(b"SCHILY.xattr.")
                    || key.starts_with(b"LIBARCHIVE.xattr.")
                    || key.starts_with(b"SCHILY.acl.")
                {
                    return Err(invalid(
                        "newc cannot preserve filesystem extended attributes or ACLs",
                    ));
                }
            }
        }
        let name = path(&entry.path_bytes())?;
        let header = entry.header();
        let kind = header.entry_type();
        let permissions = header
            .mode()
            .map_err(|e| invalid(format!("filesystem mode: {e}")))?
            & 0o7777;
        let uid = narrow(
            header
                .uid()
                .map_err(|e| invalid(format!("filesystem UID: {e}")))?,
            "filesystem UID",
        )?;
        let gid = narrow(
            header
                .gid()
                .map_err(|e| invalid(format!("filesystem GID: {e}")))?,
            "filesystem GID",
        )?;
        let mtime = narrow(
            header
                .mtime()
                .map_err(|e| invalid(format!("filesystem mtime: {e}")))?,
            "filesystem mtime",
        )?;
        let (mode, kind) = if kind.is_file() {
            let size = header
                .size()
                .map_err(|e| invalid(format!("filesystem size: {e}")))?;
            narrow(size, "filesystem file")?;
            let mut data = vec![];
            if retain_data {
                entry
                    .read_to_end(&mut data)
                    .map_err(|e| invalid(format!("filesystem contents: {e}")))?;
                budget(&mut expanded, data.len() as u64, limits.expanded_bytes)?;
            } else {
                let mut chunk = [0u8; 8192];
                loop {
                    let n = entry
                        .read(&mut chunk)
                        .map_err(|e| invalid(format!("filesystem contents: {e}")))?;
                    if n == 0 {
                        break;
                    }
                    budget(&mut expanded, n as u64, limits.expanded_bytes)?;
                }
            }
            (0o100000 | permissions, Kind::File(data))
        } else if kind.is_dir() {
            (0o40000 | permissions, Kind::Directory)
        } else if kind.is_symlink() {
            let link = entry
                .link_name_bytes()
                .ok_or_else(|| invalid("symlink target missing"))?;
            budget(&mut paths, link.len() as u64, limits.path_bytes)?;
            metadata(count, paths, limits.metadata_bytes)?;
            let link = link.to_vec();
            if link.is_empty() || link.contains(&0) {
                return Err(invalid("invalid symlink target"));
            }
            (0o120000 | permissions, Kind::Symlink(link))
        } else if kind.is_hard_link() {
            let link = entry
                .link_name_bytes()
                .ok_or_else(|| invalid("hardlink target missing"))?;
            budget(&mut paths, link.len() as u64, limits.path_bytes)?;
            metadata(count, paths, limits.metadata_bytes)?;
            let link = path(&link)?;
            (0o100000 | permissions, Kind::Hardlink(link))
        } else if kind.is_character_special() || kind.is_block_special() {
            let major = header
                .device_major()
                .map_err(|e| invalid(e.to_string()))?
                .unwrap_or(0);
            let minor = header
                .device_minor()
                .map_err(|e| invalid(e.to_string()))?
                .unwrap_or(0);
            if kind.is_character_special() {
                (0o20000 | permissions, Kind::Character(major, minor))
            } else {
                (0o60000 | permissions, Kind::Block(major, minor))
            }
        } else if kind.is_fifo() {
            (0o10000 | permissions, Kind::Fifo)
        } else {
            return Err(invalid(format!(
                "unsupported filesystem tar entry type for {}",
                name.escape_ascii()
            )));
        };
        if name.is_empty() && !matches!(kind, Kind::Directory) {
            return Err(invalid("filesystem root must be a directory"));
        }
        // A flattened snapshot has one canonical entry per path (the OCI merge
        // producer already suppresses older duplicates). This is not a layer
        // extraction engine: duplicate hardlink overwrites are ambiguous here.
        if nodes
            .insert(
                name,
                Node {
                    mode,
                    uid,
                    gid,
                    mtime,
                    kind,
                },
            )
            .is_some()
        {
            return Err(invalid(
                "flattened filesystem contains a duplicate canonical path",
            ));
        }
    }
    if !nodes.contains_key(&Vec::new()) {
        budget(&mut count, 1, entry_limit)?;
    }
    metadata(count, paths, limits.metadata_bytes)?;
    nodes.entry(vec![]).or_insert_with(directory);
    let names: Vec<_> = nodes.keys().cloned().collect();
    for name in names {
        for (i, &byte) in name.iter().enumerate() {
            if byte != b'/' {
                continue;
            }
            let parent = &name[..i];
            match nodes.get(parent) {
                Some(n) if !matches!(n.kind, Kind::Directory) => {
                    return Err(invalid("filesystem entry traverses a non-directory"));
                }
                None => {
                    budget(&mut count, 1, entry_limit)?;
                    budget(&mut paths, parent.len() as u64, limits.path_bytes)?;
                    metadata(count, paths, limits.metadata_bytes)?;
                    nodes.insert(parent.to_vec(), directory());
                }
                _ => {}
            }
        }
    }
    for name in nodes.keys() {
        resolve(&nodes, name)?;
    }
    Ok(nodes)
}
fn resolve<'a>(
    nodes: &'a BTreeMap<Vec<u8>, Node>,
    name: &'a [u8],
) -> Result<(&'a [u8], &'a Node), DefinitionError> {
    let mut current = name;
    let mut seen = BTreeSet::new();
    loop {
        if !seen.insert(current) {
            return Err(invalid("filesystem hardlink cycle"));
        }
        let node = nodes
            .get(current)
            .ok_or_else(|| invalid("filesystem hardlink target missing"))?;
        match &node.kind {
            Kind::Hardlink(next) => current = next,
            Kind::File(_) => return Ok((current, node)),
            _ if current == name => return Ok((current, node)),
            _ => {
                return Err(invalid(format!(
                    "newc hardlink {} requires a regular-file target",
                    name.escape_ascii()
                )))
            }
        }
    }
}
pub(crate) fn validate_filesystem(bytes: &[u8]) -> Result<(), DefinitionError> {
    validate_filesystem_bounded(bytes, crate::definition::ArchiveValidationLimits::UNLIMITED)
}
pub(crate) fn validate_filesystem_bounded(
    bytes: &[u8],
    limits: crate::definition::ArchiveValidationLimits,
) -> Result<(), DefinitionError> {
    filesystem_mode(bytes, false, limits).map(|_| ())
}
fn text(output: &mut Vec<u8>, value: &str) -> Result<(), DefinitionError> {
    if value.len() > FIELD_LIMIT || value.as_bytes().contains(&0) {
        return Err(invalid("invalid launch text field"));
    }
    output.extend(narrow(value.len() as u64, "launch field")?.to_le_bytes());
    output.extend(value.as_bytes());
    Ok(())
}
fn list(output: &mut Vec<u8>, values: &[String]) -> Result<(), DefinitionError> {
    if values.len() > LIST_LIMIT {
        return Err(invalid("launch list exceeds retained recipe limit"));
    }
    output.extend((values.len() as u32).to_le_bytes());
    for value in values {
        text(output, value)?;
    }
    Ok(())
}
fn recipe(launch: &Launch, prefix: &[String]) -> Result<Vec<u8>, DefinitionError> {
    if prefix.first().is_some_and(|v| v.is_empty()) {
        return Err(invalid("execution prefix executable is empty"));
    }
    if launch.argv.first().is_none_or(|v| v.is_empty()) {
        return Err(invalid("launch executable is empty"));
    }
    if !launch.working_directory.starts_with('/') {
        return Err(invalid("launch working directory must be absolute"));
    }
    let mut environment = vec![];
    for (key, value) in &launch.environment {
        if key.is_empty() || key.contains('=') || key.as_bytes().contains(&0) {
            return Err(invalid("invalid launch environment name"));
        }
        environment.push(format!("{key}={value}"));
    }
    let mut out = RECIPE_MAGIC.to_vec();
    list(&mut out, &launch.argv)?;
    list(&mut out, prefix)?;
    list(&mut out, &environment)?;
    text(&mut out, &launch.working_directory)?;
    text(&mut out, &launch.user)?;
    Ok(out)
}
/// A regular file of at least this many bytes has its data at a page offset of
/// the boot archive, so a guest kernel can take the archive's pages as the
/// file's pages instead of copying them. Files this size and larger hold over
/// 90 % of an image's bytes; below it the padding outweighs the copy it saves.
const ALIGNED_FILE_BYTES: usize = 16 * 1024;
/// The guest page the data is aligned to (4 KiB on every guest kernel).
const ARCHIVE_PAGE: usize = 4096;
/// Linux's PATH_MAX: the kernel skips an entry whose name, with its NUL, is
/// longer, so padding never takes a name past it.
const NEWC_NAME_LIMIT: usize = 4096;
/// Every boot segment is a whole number of these, padded with NULs after its
/// trailer, so each segment starts on a page of the archive and of guest RAM:
/// 16 KiB is the host page of Apple Silicon, so a worker can map each stored
/// segment at its place. Linux and the engine's reader skip NULs between
/// newc archives.
pub const SEGMENT_ALIGN: usize = 16 * 1024;
struct Newc {
    output: Vec<u8>,
    next: u32,
    /// Where `output` starts in the boot archive: alignment is relative to
    /// the archive, and so to guest RAM, where the archive starts on a page.
    start: usize,
    /// Smallest regular file whose data is page-aligned.
    aligned_from: usize,
}
impl Newc {
    /// An empty archive that starts `start` bytes into the boot archive.
    fn new(start: usize, aligned_from: usize) -> Self {
        Self {
            output: Vec::new(),
            next: 0,
            start,
            aligned_from,
        }
    }
    /// The name field for an entry, NUL-terminated. A regular file of at least
    /// `aligned_from` bytes gets more NULs, up to where its data starts on a
    /// page of the archive. Linux reads the name as a C string (it takes the
    /// field's length only to find the data and requires its last byte to be
    /// NUL), so the path is unchanged; a name that would pass `NEWC_NAME_LIMIT`
    /// stays as it is and its file unaligned.
    fn name_field(&self, name: &[u8], mode: u32, size: usize) -> usize {
        let plain = name.len() + 1;
        if size < self.aligned_from || mode & 0o170000 != 0o100000 {
            return plain;
        }
        let end = self.start + self.output.len() + 110 + plain;
        let padded = plain + (ARCHIVE_PAGE - end % ARCHIVE_PAGE) % ARCHIVE_PAGE;
        if padded <= NEWC_NAME_LIMIT {
            padded
        } else {
            plain
        }
    }
    fn inode(&mut self) -> Result<u32, DefinitionError> {
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| invalid("newc inode IDs exhausted"))?;
        Ok(self.next)
    }
    fn entry(
        &mut self,
        name: &[u8],
        inode: u32,
        node: &Node,
        nlink: u32,
        data: &[u8],
    ) -> Result<(), DefinitionError> {
        let size = narrow(data.len() as u64, "newc file")?;
        let field = self.name_field(name, node.mode, data.len());
        let namesize = narrow(field as u64, "newc name")?;
        let (major, minor) = match node.kind {
            Kind::Character(a, b) | Kind::Block(a, b) => (a, b),
            _ => (0, 0),
        };
        write!(self.output,"070701{inode:08x}{:08x}{:08x}{:08x}{nlink:08x}{:08x}{size:08x}{:08x}{:08x}{major:08x}{minor:08x}{namesize:08x}{:08x}",node.mode,node.uid,node.gid,node.mtime,0,0,0).map_err(|e|invalid(e.to_string()))?;
        self.output.extend(name);
        self.output
            .resize(self.output.len() + field - name.len(), 0);
        self.pad();
        self.output.extend(data);
        self.pad();
        Ok(())
    }
    /// Pad to the archive's next 4-byte boundary.
    fn pad(&mut self) {
        while !(self.start + self.output.len()).is_multiple_of(4) {
            self.output.push(0);
        }
    }
    /// End the segment: its trailer, then NULs to the next [`SEGMENT_ALIGN`]
    /// boundary of the boot archive.
    fn finish(mut self) -> Result<Vec<u8>, DefinitionError> {
        self.owned(b"TRAILER!!!", 0, &[])?;
        let end = (self.start + self.output.len()).next_multiple_of(SEGMENT_ALIGN);
        self.output.resize(end - self.start, 0);
        Ok(self.output)
    }
    fn owned(&mut self, name: &[u8], mode: u32, data: &[u8]) -> Result<(), DefinitionError> {
        let inode = self.inode()?;
        self.entry(
            name,
            inode,
            &Node {
                mode,
                uid: 0,
                gid: 0,
                mtime: 0,
                kind: Kind::File(vec![]),
            },
            1,
            data,
        )
    }
}
/// A boot archive as ordered newc segments. Linux unpacks concatenated newc
/// archives in order: each ends with its own trailer, which also ends its
/// hard-link table, and NULs up to a [`SEGMENT_ALIGN`] boundary, which the
/// unpacker skips. [`Self::concat`] is therefore the initramfs a machine
/// boots, and every segment starts on a page of it. Each segment is a whole
/// archive, no hard link crosses two, and each names the directories its
/// entries need. Large files are page-aligned within the boot archive
/// ([`ALIGNED_FILE_BYTES`]), counted from the segment's start, which is a
/// page of the archive.
// Split by what each part depends on, so machines of one image and engine
// share the image segment byte for byte, and those that also need the same
// formatter share the runtime segment. Sharing is by identical bytes only:
// callers store and look up segments by content digest, never by the inputs
// they were rendered from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootSegments {
    /// One per machine: the bootstrap's base archive, if any, then the guest
    /// directories and console, the launch recipe, setup and clock.
    pub machine: Vec<u8>,
    /// One per backend build and need for a formatter, so it varies by
    /// backend: the backend's init, its formatter when named volumes need
    /// it, and on PV the protected runtime tree at `/seedbox/progress`.
    pub runtime: Vec<u8>,
    /// Everything under `/rootfs`: the filesystem view's tree, plus the
    /// runtime's own `/seedbox` directory when the view has none. That entry
    /// (its mode and owner, or its absence) depends on the runtime, so the
    /// segment is one per view and runtime, not per view alone.
    pub image: Vec<u8>,
}
impl BootSegments {
    /// The segments in boot order.
    pub fn parts(&self) -> [&[u8]; 3] {
        [&self.machine, &self.runtime, &self.image]
    }
    /// The archive a machine boots: the segments one after another.
    pub fn concat(&self) -> Vec<u8> {
        self.parts().concat()
    }
}
/// Build an owned newc boot archive from the supplied prepared workload and bootstrap.
/// Inputs remain unchanged; guest paths are packaged as bytes, never extracted on
/// the host. An empty init, invalid archive/launch recipe, or unrepresentable
/// newc metadata returns a DefinitionError without publishing a partial archive.
/// No guest instructions, host builders, clock reads or RNG draws occur.
pub fn boot_archive(
    application: &PreparedApplication,
    bootstrap: &GuestBootstrap,
) -> Result<Vec<u8>, DefinitionError> {
    package(
        application,
        bootstrap,
        &[],
        None,
        None,
        None,
        ALIGNED_FILE_BYTES,
    )
    .map(|segments| segments.concat())
}
/// Owned workload/runtime tree and execution prefix derived for boot packaging.
/// The original prepared application remains independent and reusable. The
/// prefix is passed to the guest launch recipe, not executed on the host;
/// boot_derived validates and packages these supplied values when called.
pub struct DerivedApplication {
    pub application: PreparedApplication,
    pub execution_prefix: Vec<String>,
}
/// Package the owned derived workload and its prefix with the explicit bootstrap.
/// Has boot_archive ownership, validation and error behavior, adding the stored
/// prefix to the guest launch recipe. No input is mutated or host program run.
pub fn boot_derived(
    application: &DerivedApplication,
    bootstrap: &GuestBootstrap,
) -> Result<Vec<u8>, DefinitionError> {
    package(
        &application.application,
        bootstrap,
        &application.execution_prefix,
        None,
        None,
        None,
        ALIGNED_FILE_BYTES,
    )
    .map(|segments| segments.concat())
}
/// Package explicit configured setup alongside the unchanged launch recipe.
/// Named volumes require a separate static formatter matching the bootstrap
/// init's ELF architecture. No formatter is included or required without them.
/// This owns boot_archive's no-execution/source-immutability contract, validates
/// the closed environment recipe, and never extracts Linux paths on the host.
// Setup is service-owned boot input, not an obligatory field
// on every MachineDefinition or a generic machine inspection/serialization API.
pub fn boot_archive_configured(
    application: &PreparedApplication,
    bootstrap: &GuestBootstrap,
    environment: &GuestEnvironment,
    formatter: Option<&[u8]>,
) -> Result<BootSegments, DefinitionError> {
    package(
        application,
        bootstrap,
        &[],
        Some(environment),
        formatter,
        None,
        ALIGNED_FILE_BYTES,
    )
}
/// Package a derived runtime and explicit setup, without mutating either.
/// The canonical private DynamoRIO prefix reserves 96 descriptors in addition
/// to the environment's visible nofile limit and is mounted read-only at boot;
/// other prefixes do not imply this reserve or runtime mount. Formatter rules
/// and no-host-execution guarantees are those of boot_archive_configured.
// The derived prefix itself selects the runtime reserve; separate backend or
// Driver configuration would hide what changes the boot bytes.
pub fn boot_derived_configured(
    application: &DerivedApplication,
    bootstrap: &GuestBootstrap,
    environment: &GuestEnvironment,
    formatter: Option<&[u8]>,
) -> Result<BootSegments, DefinitionError> {
    package(
        &application.application,
        bootstrap,
        &application.execution_prefix,
        Some(environment),
        formatter,
        None,
        ALIGNED_FILE_BYTES,
    )
}
/// Package a workload, a separately supplied runtime tree and explicit setup.
/// With the canonical private DynamoRIO prefix the two are never merged: the
/// runtime is rendered into the runtime segment and the image segment depends
/// on the workload's filesystem and, through the `/seedbox` directory a view
/// without one takes from it, on the runtime (see [`BootSegments::image`]),
/// with the bytes and tree [`boot_derived_configured`] gives for
/// [`with_runtime`]'s merge. Other prefixes merge the runtime into the
/// workload first. Rules are otherwise those of boot_derived_configured.
// Each machine still renders its image segment, but from the view as it is:
// no merged copy of the rootfs is re-tarred and parsed per machine.
pub fn boot_runtime_configured(
    application: &PreparedApplication,
    runtime: &FilesystemArchive,
    prefix: &[String],
    bootstrap: &GuestBootstrap,
    environment: &GuestEnvironment,
    formatter: Option<&[u8]>,
) -> Result<BootSegments, DefinitionError> {
    if !protects_runtime(prefix) {
        let derived = with_runtime(application, runtime, prefix)?;
        return boot_derived_configured(&derived, bootstrap, environment, formatter);
    }
    package(
        application,
        bootstrap,
        prefix,
        Some(environment),
        formatter,
        Some(Runtime::Overlay(runtime)),
        ALIGNED_FILE_BYTES,
    )
}

enum Runtime<'a> {
    Overlay(&'a FilesystemArchive),
    #[cfg(feature = "pv-translator")]
    Translated {
        launch: seedbox_pv_translator::launch::Launch,
        image: &'a [u8],
    },
}

#[cfg(feature = "pv-translator")]
pub use seedbox_pv_translator::launch::IMAGE_SIZE as ARM64_COMPILER_SIZE;

/// The opt-in kernel uses an embedded AMD64 compiler or a retained ARM64
/// compiler image. Neither is installed in the application's filesystem.
#[cfg(feature = "pv-translator")]
pub enum Translator {
    Arm64(Vec<u8>),
    Amd64,
}

/// Only the application child arms its next successful native exec.
#[cfg(feature = "pv-translator")]
pub fn boot_translated(
    application: &PreparedApplication,
    bootstrap: &GuestBootstrap,
    environment: Option<&GuestEnvironment>,
    formatter: Option<&[u8]>,
    period: u32,
    translator: &Translator,
) -> Result<BootSegments, DefinitionError> {
    use seedbox_pv_translator::launch::Launch;
    let (launch, image) = match translator {
        Translator::Arm64(image) => (
            Launch::new(period.into(), image.len() as u64),
            image.as_slice(),
        ),
        Translator::Amd64 => (Launch::amd64(period), &[][..]),
    };
    let launch =
        launch.ok_or_else(|| invalid("invalid PV progress period or compiler image length"))?;
    package(
        application,
        bootstrap,
        &[],
        environment,
        formatter,
        Some(Runtime::Translated { launch, image }),
        ALIGNED_FILE_BYTES,
    )
}
const PROTECTED: &[u8] = b"seedbox/progress";
fn protected(name: &[u8]) -> bool {
    name == PROTECTED || (name.starts_with(PROTECTED) && name.get(PROTECTED.len()) == Some(&b'/'))
}
fn protects_runtime(prefix: &[String]) -> bool {
    prefix
        .first()
        .is_some_and(|p| p == "/seedbox/progress/bin64/drrun")
}
fn rootfs(name: &[u8]) -> Vec<u8> {
    let mut path = b"rootfs".to_vec();
    if !name.is_empty() {
        path.push(b'/');
        path.extend(name);
    }
    path
}
/// Write the names of `nodes` that `place` maps to an archive path, in name
/// order. Hard-link groups count and carry data among those names only, so a
/// group never spans two segments.
fn tree(
    archive: &mut Newc,
    nodes: &BTreeMap<Vec<u8>, Node>,
    place: impl Fn(&[u8]) -> Option<Vec<u8>>,
) -> Result<(), DefinitionError> {
    let mut groups: BTreeMap<Vec<u8>, (u32, u32)> = BTreeMap::new();
    for name in nodes.keys().filter(|name| place(name).is_some()) {
        let (key, node) = resolve(nodes, name)?;
        if matches!(node.kind, Kind::File(_)) {
            let group = groups.entry(key.to_vec()).or_insert((0, 0));
            group.1 = group
                .1
                .checked_add(1)
                .ok_or_else(|| invalid("hardlink count exceeds newc range"))?;
        }
    }
    let mut written = BTreeSet::new();
    for name in nodes.keys() {
        let Some(path) = place(name) else {
            continue;
        };
        let (key, node) = resolve(nodes, name)?;
        let (inode, nlink, data) = match &node.kind {
            Kind::File(data) => {
                let group = groups
                    .get_mut(key)
                    .ok_or_else(|| invalid("newc hardlink group missing"))?;
                if group.0 == 0 {
                    group.0 = archive.inode()?;
                }
                (
                    group.0,
                    group.1,
                    if written.insert(key.to_vec()) {
                        data.as_slice()
                    } else {
                        &[]
                    },
                )
            }
            Kind::Symlink(data) => (archive.inode()?, 1, data.as_slice()),
            _ => (
                archive.inode()?,
                if matches!(node.kind, Kind::Directory) {
                    2
                } else {
                    1
                },
                &[][..],
            ),
        };
        archive.entry(&path, inode, node, nlink, data)?;
    }
    Ok(())
}
fn package(
    application: &PreparedApplication,
    bootstrap: &GuestBootstrap,
    prefix: &[String],
    environment: Option<&GuestEnvironment>,
    formatter: Option<&[u8]>,
    runtime: Option<Runtime<'_>>,
    aligned_from: usize,
) -> Result<BootSegments, DefinitionError> {
    let plain = recipe(&application.launch, prefix)?;
    let (runtime, launch) = match runtime {
        Some(Runtime::Overlay(tree)) => (Some(tree), plain),
        #[cfg(feature = "pv-translator")]
        Some(Runtime::Translated { launch, image }) => {
            let header = launch.encode();
            let mut bytes = Vec::with_capacity(header.len() + image.len() + plain.len());
            bytes.extend_from_slice(&header);
            bytes.extend_from_slice(image);
            bytes.extend_from_slice(&plain);
            (None, bytes)
        }
        None => (None, plain),
    };
    let setup = environment
        .map(|e| environment::recipe(e, prefix))
        .transpose()?;
    // Configured PV keeps its protected runtime outside the application
    // tree until the guest bind-mounts it read-only, after named volumes.
    // Otherwise a /seedbox volume could hide the instrumented bootstrap.
    let protected_runtime = environment.is_some() && protects_runtime(prefix);
    let formatter = if environment.is_some_and(|e| !e.named_volumes.is_empty()) {
        let bytes = formatter.ok_or_else(|| {
            invalid("named guest volumes require the guest mke2fs bootstrap asset")
        })?;
        let machine = bootstrap
            .init
            .get(18..20)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .filter(|m| matches!(m, 62 | 183))
            .ok_or_else(|| invalid("guest formatter requires a supported static ELF init"))?;
        crate::machine::assets::elf(&bootstrap.init, machine, true)
            .map_err(|e| invalid(format!("guest init: {e}")))?;
        crate::machine::assets::elf(bytes, machine, true)
            .map_err(|e| invalid(format!("guest formatter: {e}")))?;
        Some(bytes)
    } else {
        None
    };
    if bootstrap.init.is_empty() {
        return Err(invalid("guest bootstrap init is empty"));
    }
    let mut nodes = filesystem(&application.filesystem.bytes)?;
    let overlay = runtime.map(|runtime| overlay(&runtime.bytes)).transpose()?;
    // As with_runtime's merge: the view keeps its own /seedbox, and a view
    // without one gets the runtime's (as written, or the directory its
    // entries imply). A runtime with no /seedbox adds nothing.
    if let Some(overlay) = &overlay {
        let seedbox = b"seedbox".as_slice();
        match (nodes.get(seedbox), overlay.get(seedbox)) {
            (Some(view), _)
                if !matches!(view.kind, Kind::Directory)
                    && overlay.keys().any(|n| protected(n)) =>
            {
                return Err(invalid("filesystem entry traverses a non-directory"));
            }
            (None, Some(runtime)) => {
                nodes.insert(seedbox.to_vec(), runtime.clone());
            }
            _ => {}
        }
    }
    // The protected runtime and the image are separate segments, and a hard
    // link cannot cross a segment's trailer.
    if protected_runtime && overlay.is_none() {
        let mut sides: BTreeMap<&[u8], bool> = BTreeMap::new();
        for name in nodes.keys() {
            let (key, node) = resolve(&nodes, name)?;
            if matches!(node.kind, Kind::File(_))
                && *sides.entry(key).or_insert(protected(name)) != protected(name)
            {
                return Err(invalid(
                    "a hard link joins the protected runtime and the application tree",
                ));
            }
        }
    }
    Ok(BootSegments {
        machine: machine_segment(bootstrap, &launch, setup.as_deref(), aligned_from)?,
        runtime: runtime_segment(
            &bootstrap.init,
            formatter,
            match (&overlay, protected_runtime) {
                (Some(overlay), _) => Some(overlay),
                (None, true) => Some(&nodes),
                (None, false) => None,
            },
            aligned_from,
        )?,
        image: {
            let mut archive = Newc::new(0, aligned_from);
            tree(&mut archive, &nodes, |name| {
                (!protected_runtime || !protected(name)).then(|| rootfs(name))
            })?;
            archive.finish()?
        },
    })
}
/// A runtime tree, merged by with_runtime or kept in its own segment by
/// package: protected names only, under a plain `seedbox` directory.
fn overlay(bytes: &[u8]) -> Result<BTreeMap<Vec<u8>, Node>, DefinitionError> {
    let nodes = filesystem(bytes)?;
    for (path, node) in &nodes {
        let directory = matches!(node.kind, Kind::Directory);
        if !(path.is_empty() || (path == b"seedbox" && directory) || protected(path)) {
            return Err(invalid(
                "runtime overlay escapes protected helper namespace",
            ));
        }
    }
    Ok(nodes)
}
fn machine_segment(
    bootstrap: &GuestBootstrap,
    recipe: &[u8],
    setup: Option<&[u8]>,
    aligned_from: usize,
) -> Result<Vec<u8>, DefinitionError> {
    let mut out = bootstrap.base_initramfs.clone();
    out.resize(out.len().next_multiple_of(4), 0);
    let mut archive = Newc::new(out.len(), aligned_from);
    for name in [b"dev".as_slice(), b"proc", b"sys", b"seedbox"] {
        archive.owned(name, 0o40755, &[])?;
    }
    // Device identity is Linux console 5:1, not a normal empty file.
    let console_inode = archive.inode()?;
    archive.entry(
        b"dev/console",
        console_inode,
        &Node {
            mode: 0o20600,
            uid: 0,
            gid: 0,
            mtime: 0,
            kind: Kind::Character(5, 1),
        },
        1,
        &[],
    )?;
    archive.owned(b"seedbox/application.bin", 0o100400, recipe)?;
    if let Some(setup) = setup {
        archive.owned(b"seedbox/environment.bin", 0o100400, setup)?;
    }
    // Realtime epoch for every boot; the shared PID 1 sets CLOCK_REALTIME
    // to epoch plus the machine counter plus the boot's offset kernel
    // argument before Ready. The offset is per boot, so not archived here.
    let mut clock = b"SBXCLK1\0".to_vec();
    clock.extend(bootstrap.epoch_seconds.to_le_bytes());
    archive.owned(b"seedbox/clock.bin", 0o100400, &clock)?;
    out.extend(archive.finish()?);
    Ok(out)
}
fn runtime_segment(
    init: &[u8],
    formatter: Option<&[u8]>,
    protected_tree: Option<&BTreeMap<Vec<u8>, Node>>,
    aligned_from: usize,
) -> Result<Vec<u8>, DefinitionError> {
    // Starts on a segment boundary, so alignment within it is alignment in
    // the boot archive.
    let mut archive = Newc::new(0, aligned_from);
    // The machine segment made /seedbox already; naming it again when this
    // segment puts files beneath it keeps the segment whole. Linux keeps an
    // existing directory and applies the entry's (identical) owner and mode.
    if formatter.is_some() || protected_tree.is_some() {
        archive.owned(b"seedbox", 0o40755, &[])?;
    }
    archive.owned(b"init", 0o100755, init)?;
    if let Some(bytes) = formatter {
        archive.owned(b"seedbox/mke2fs", 0o100755, bytes)?;
    }
    if let Some(nodes) = protected_tree {
        tree(&mut archive, nodes, |name| {
            protected(name).then(|| name.to_vec())
        })?;
    }
    archive.finish()
}
/// Derive a complete runtime tree and argv wrapper in a protected namespace.
/// The caller supplies every runtime file (loader/libraries/client), not just a
/// binary. Original workload inputs remain reusable. Read-only guest mounting
/// and actual architecture-specific instrumentation are separate backend work.
pub fn with_runtime(
    application: &PreparedApplication,
    runtime: &FilesystemArchive,
    prefix: &[String],
) -> Result<DerivedApplication, DefinitionError> {
    let mut nodes = filesystem(&application.filesystem.bytes)?;
    let overlay = overlay(&runtime.bytes)?;
    // Preserve links between surviving workload names even when the original
    // inode's first tar name is shadowed by the protected runtime tree.
    let original = nodes.clone();
    let mut surviving: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for (name, node) in &mut nodes {
        if protected(name) {
            continue;
        }
        let (key, target) = resolve(&original, name)?;
        if matches!(target.kind, Kind::File(_)) {
            let canonical = surviving
                .entry(key.to_vec())
                .or_insert_with(|| name.clone())
                .clone();
            *node = target.clone();
            if canonical != *name {
                node.kind = Kind::Hardlink(canonical);
            }
        }
    }

    nodes.retain(|path, _| !protected(path));
    for (path, node) in overlay {
        if path.is_empty() {
            continue;
        }
        if path == b"seedbox" {
            nodes.entry(path).or_insert(node);
            continue;
        }
        nodes.insert(path, node);
    }
    let mut tar = tar::Builder::new(vec![]);
    for (path, node) in nodes {
        let mut header = tar::Header::new_gnu();
        header.set_uid(node.uid.into());
        header.set_gid(node.gid.into());
        header.set_mode(node.mode & 0o7777);
        header.set_mtime(node.mtime.into());
        let (kind, data, link) = match node.kind {
            Kind::File(data) => (tar::EntryType::Regular, data, None),
            Kind::Directory => (tar::EntryType::Directory, vec![], None),
            Kind::Symlink(link) => (tar::EntryType::Symlink, vec![], Some(link)),
            Kind::Hardlink(link) => (tar::EntryType::Link, vec![], Some(link)),
            Kind::Character(a, b) => {
                header
                    .set_device_major(a)
                    .map_err(|e| invalid(e.to_string()))?;
                header
                    .set_device_minor(b)
                    .map_err(|e| invalid(e.to_string()))?;
                (tar::EntryType::Char, vec![], None)
            }
            Kind::Block(a, b) => {
                header
                    .set_device_major(a)
                    .map_err(|e| invalid(e.to_string()))?;
                header
                    .set_device_minor(b)
                    .map_err(|e| invalid(e.to_string()))?;
                (tar::EntryType::Block, vec![], None)
            }
            Kind::Fifo => (tar::EntryType::Fifo, vec![], None),
        };
        header.set_entry_type(kind);
        header.set_size(data.len() as u64);
        // Header paths can contain Linux bytes even on a non-Linux host.
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::OsStr::from_bytes(if path.is_empty() { b"." } else { &path });
        if let Some(link) = link {
            tar.append_link(&mut header, path, std::ffi::OsStr::from_bytes(&link))
                .map_err(|e| invalid(e.to_string()))?;
        } else {
            tar.append_data(&mut header, path, data.as_slice())
                .map_err(|e| invalid(e.to_string()))?;
        }
    }
    let bytes = tar.into_inner().map_err(|e| invalid(e.to_string()))?;
    recipe(&application.launch, prefix)?;
    Ok(DerivedApplication {
        application: PreparedApplication {
            filesystem: FilesystemArchive::new(bytes)?,
            launch: application.launch.clone(),
        },
        execution_prefix: prefix.to_vec(),
    })
}
#[cfg(test)]
mod segment_tests;

#[cfg(test)]
mod tests;
