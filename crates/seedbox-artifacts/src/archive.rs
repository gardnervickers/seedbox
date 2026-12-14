//! Portable checkpoint definitions and their verified binary closure.
//!
//! Archives contain one `simulation.json`, followed by exactly the referenced
//! `objects/<sha256>` regular files. Archive paths are never extracted; any
//! descriptive host paths in retained diagnostics are never followed on import.
use crate::{
    store::{ContentDigest, ContentStore, Staged},
    Error, Result,
};
use seedbox_spec::definition::{Asset, Definition, Start};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
};

const MAX_OBJECTS: usize = 8192;
const MANIFEST: &str = "simulation.json";
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_MAX_BYTES: u64 = seedbox_api::BUNDLE_MAX_BYTES;

fn collect(definition: &Definition, assets: &mut BTreeSet<ContentDigest>) -> Result<()> {
    crate::checkpoint::validate(&definition.start)?;
    definition
        .start
        .validate_overrides(&definition.overrides)
        .map_err(Error::Integrity)?;
    let digest = |asset: &Asset| -> Result<ContentDigest> {
        asset
            .0
            .strip_prefix("sha256:")
            .ok_or_else(|| Error::Integrity("invalid archive asset reference".into()))?
            .to_owned()
            .try_into()
    };
    // The resolved definition owns this closure even if execution never produced
    // a record. Checkpoint definitions can retain a different factory inventory.
    if let Some(closure) = definition.runtime.execution.get("driver_world") {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DriverClosure {
            executable: ContentDigest,
            manifest: ContentDigest,
            objects: Vec<ContentDigest>,
        }
        let closure: DriverClosure = serde_json::from_value(closure.clone())?;
        assets.insert(closure.executable);
        assets.insert(closure.manifest);
        assets.extend(closure.objects);
    }
    for machine in definition
        .machines
        .values()
        .chain(std::iter::once(&definition.oracle))
    {
        assets.insert(digest(&machine.boot_archive)?);
    }
    if let Start::Checkpoint {
        manifest,
        assets: binaries,
    } = &definition.start
    {
        fn references(value: &serde_json::Value, assets: &BTreeMap<String, Asset>) -> Result<()> {
            match value {
                serde_json::Value::Object(values) => {
                    if let Some(hash) = values.get("sha256").and_then(|v| v.as_str()) {
                        for key in ["artifact", "path"] {
                            if let Some(path) = values.get(key) {
                                let name = path
                                    .as_str()
                                    .and_then(|p| p.strip_prefix("asset:"))
                                    .ok_or_else(|| {
                                        Error::Integrity(
                                            "checkpoint binary must use a captured asset reference"
                                                .into(),
                                        )
                                    })?;
                                let asset = assets.get(name).ok_or_else(|| {
                                    Error::Integrity("checkpoint binary asset missing".into())
                                })?;
                                if asset.0.strip_prefix("sha256:") != Some(hash) {
                                    return Err(Error::Integrity(
                                        "checkpoint binary checksum and asset disagree".into(),
                                    ));
                                }
                            }
                        }
                    }
                    for value in values.values() {
                        references(value, assets)?;
                    }
                }
                serde_json::Value::Array(values) => {
                    for value in values {
                        references(value, assets)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        references(manifest, binaries)?;
        for asset in binaries.values() {
            assets.insert(digest(asset)?);
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Total wire bytes, including tar headers and padding.
    pub max_bytes: u64,
    pub cancellation: crate::execution::CancellationToken,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            cancellation: Default::default(),
        }
    }
}
impl Options {
    fn check(&self) -> Result<()> {
        if self.max_bytes == 0 {
            return Err(Error::Integrity(
                "archive byte limit must be positive".into(),
            ));
        }
        if self.cancellation.is_cancelled() {
            return Err(Error::Integrity("archive transfer cancelled".into()));
        }
        Ok(())
    }
}
struct Transfer<T> {
    inner: T,
    remaining: u64,
    cancellation: crate::execution::CancellationToken,
}
impl<T> Transfer<T> {
    fn check(&self) -> std::io::Result<()> {
        if self.cancellation.is_cancelled() {
            return Err(std::io::Error::other("archive transfer cancelled"));
        }
        Ok(())
    }
}
impl<T: Read> Read for Transfer<T> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.check()?;
        let count = self.inner.read(bytes)?;
        self.remaining = self
            .remaining
            .checked_sub(count as u64)
            .ok_or_else(|| std::io::Error::other("archive exceeds wire byte limit"))?;
        Ok(count)
    }
}
impl<T: Write> Write for Transfer<T> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.check()?;
        if bytes.len() as u64 > self.remaining {
            return Err(std::io::Error::other("archive exceeds wire byte limit"));
        }
        let count = self.inner.write(bytes)?;
        self.remaining -= count as u64;
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.check()?;
        self.inner.flush()
    }
}

/// tar's block size: headers, padding and the end blocks are whole blocks.
const BLOCK: u64 = 512;

/// A checkpoint file ready to stream from the store. Its exact length is known
/// before the first byte, so a transfer can declare it and a reader can refuse
/// a short file.
pub struct Export {
    manifest: Vec<u8>,
    objects: Vec<(ContentDigest, u64)>,
    size: u64,
}

impl Export {
    fn new(
        manifest: Vec<u8>,
        assets: BTreeSet<ContentDigest>,
        store: &ContentStore,
        options: &Options,
    ) -> Result<Self> {
        options.check()?;
        if manifest.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(Error::Integrity("archive manifest exceeds 16 MiB".into()));
        }
        // A header and the padded bytes per entry, then two zero end blocks.
        let entry = |size: u64| size.div_ceil(BLOCK).checked_add(1)?.checked_mul(BLOCK);
        let overflow = || Error::Integrity("archive size overflow".into());
        let mut size = entry(manifest.len() as u64)
            .and_then(|size| size.checked_add(2 * BLOCK))
            .ok_or_else(overflow)?;
        let mut objects = Vec::with_capacity(assets.len());
        for asset in assets {
            let length = store.size(&asset)?;
            size = entry(length)
                .and_then(|entry| size.checked_add(entry))
                .ok_or_else(overflow)?;
            objects.push((asset, length));
        }
        if size > options.max_bytes {
            return Err(Error::Integrity(format!(
                "archive exceeds {} bytes",
                options.max_bytes
            )));
        }
        Ok(Self {
            manifest,
            objects,
            size,
        })
    }

    /// The objects the file carries.
    pub fn objects(&self) -> impl Iterator<Item = &ContentDigest> {
        self.objects.iter().map(|(digest, _)| digest)
    }

    /// Total wire bytes, including tar headers, padding and end blocks.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Stream each object straight from the store with `ContentStore::copy_to`:
    /// one this process already hashed, unchanged since, is copied without
    /// hashing again; any other is verified as it is read. An object whose
    /// length or stamp changed, or that no longer matches its digest, fails
    /// within `size` bytes: the output is then short, never long, and must not
    /// be published. A file larger than `options.max_bytes` is refused
    /// unwritten.
    pub fn write_to(
        &self,
        store: &ContentStore,
        output: impl Write,
        options: &Options,
    ) -> Result<()> {
        options.check()?;
        if self.size > options.max_bytes {
            return Err(Error::Integrity(format!(
                "archive exceeds {} bytes",
                options.max_bytes
            )));
        }
        let mut output = Transfer {
            inner: output,
            remaining: self.size,
            cancellation: options.cancellation.clone(),
        };
        entry(
            &mut output,
            MANIFEST,
            self.manifest.len() as u64,
            |output| Ok(output.write_all(&self.manifest)?),
        )?;
        for (digest, size) in &self.objects {
            let path = format!("objects/{}", digest.hex());
            entry(&mut output, &path, *size, |output| {
                let mut exact = Exact {
                    inner: output,
                    remaining: *size,
                };
                store.copy_to(digest, &mut exact)?;
                if exact.remaining != 0 {
                    return Err(Error::Integrity(
                        "archive object changed during export".into(),
                    ));
                }
                Ok(())
            })?;
        }
        output.write_all(&[0; 2 * BLOCK as usize])?;
        output.flush()?;
        Ok(())
    }
}

/// Exactly the entry's declared bytes; more is an error.
struct Exact<W> {
    inner: W,
    remaining: u64,
}
impl<W: Write> Write for Exact<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(std::io::Error::other(
                "archive object changed during export",
            ));
        }
        let count = self.inner.write(bytes)?;
        self.remaining -= count as u64;
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// One regular-file entry, as `tar::Builder::append_data` writes it.
fn entry<W: Write>(
    output: &mut W,
    path: &str,
    size: u64,
    body: impl FnOnce(&mut W) -> Result<()>,
) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_path(path)?;
    header.set_size(size);
    header.set_mode(0o600);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    output.write_all(header.as_bytes())?;
    body(output)?;
    let padding = (BLOCK - size % BLOCK) % BLOCK;
    output.write_all(&[0; BLOCK as usize][..padding as usize])?;
    Ok(())
}

/// An archive's objects, each written and hashed once into an unnamed file in
/// the directory it will be named in. Nothing is named until `publish`;
/// dropping this removes the files.
struct Staging {
    store: ContentStore,
    objects: Vec<Staged>,
}

fn import_payload<T>(
    input: impl Read,
    store: &ContentStore,
    options: &Options,
    decode: impl FnOnce(&[u8]) -> Result<(T, BTreeSet<ContentDigest>, BTreeSet<ContentDigest>)>,
) -> Result<(T, Staging)> {
    options.check()?;
    let max_bytes = options.max_bytes;
    let mut archive = tar::Archive::new(Transfer {
        inner: input,
        remaining: max_bytes,
        cancellation: options.cancellation.clone(),
    });
    // Raw entries expose extension headers rather than letting tar interpret
    // them into aliases or long names. This format has no extension headers.
    let mut entries = archive.entries()?.raw(true);
    let mut manifest = entries
        .next()
        .ok_or_else(|| Error::Integrity("archive is empty".into()))??;
    if manifest.path_bytes().as_ref() != MANIFEST.as_bytes()
        || !manifest.header().entry_type().is_file()
    {
        return Err(Error::Integrity(
            "expected checkpoint archive (simulation.json first)".into(),
        ));
    }
    let size = manifest.size();
    if size > MAX_MANIFEST_BYTES || size > max_bytes {
        return Err(Error::Integrity(
            "archive manifest exceeds transfer limit".into(),
        ));
    }
    let mut bytes = Vec::new();
    manifest.read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size {
        return Err(Error::Integrity("truncated archive manifest".into()));
    }
    let (payload, expected, binaries) = decode(&bytes)?;
    let mut seen = BTreeSet::new();
    let mut objects = Vec::with_capacity(expected.len());
    let mut total = size;
    for entry in entries {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            return Err(Error::Integrity(
                "archive entries must be regular files".into(),
            ));
        }
        let path = entry.path_bytes();
        let hex = path
            .strip_prefix(b"objects/")
            .ok_or_else(|| Error::Integrity("unexpected archive entry".into()))?;
        let digest: ContentDigest = std::str::from_utf8(hex)
            .map_err(|_| Error::Integrity("invalid archive object name".into()))?
            .to_owned()
            .try_into()?;
        if !expected.contains(&digest) || !seen.insert(digest.clone()) {
            return Err(Error::Integrity(
                "undeclared or duplicate archive object".into(),
            ));
        }
        total = total
            .checked_add(entry.size())
            .ok_or_else(|| Error::Integrity("archive size overflow".into()))?;
        if total > max_bytes {
            return Err(Error::Integrity(format!(
                "archive payload exceeds {max_bytes} bytes"
            )));
        }
        // Imported binaries the cache does not already hold are owned: the
        // server reclaims them once no resource names them.
        let binary = binaries.contains(&digest);
        let object = store.stage(&mut entry, binary, binary)?;
        if *object.digest() != digest {
            return Err(Error::Integrity("archive object checksum mismatch".into()));
        }
        objects.push(object);
    }
    if seen != expected {
        return Err(Error::Integrity(
            "archive is missing referenced objects".into(),
        ));
    }
    // Reject concatenated archives and arbitrary trailers, rather than silently
    // accepting a valid prefix. tar consumes the first zero end block.
    let mut tail = Vec::new();
    archive.into_inner().take(1025).read_to_end(&mut tail)?;
    if tail.len() != 512 || tail.iter().any(|byte| *byte != 0) {
        return Err(Error::Integrity(
            "invalid archive end blocks or trailing data".into(),
        ));
    }
    Ok((
        payload,
        Staging {
            store: store.clone(),
            objects,
        },
    ))
}

impl Staging {
    /// Name each object: a rename, or a verify of one already present.
    fn publish(self, options: &Options) -> Result<()> {
        for object in self.objects {
            options.check()?;
            self.store.publish(object)?;
        }
        Ok(())
    }
}

/// A resumable checkpoint contains only execution inputs and their binary closure.
/// It neither requires nor recreates the source catalogue resource.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointManifest {
    format: String,
    sha256: ContentDigest,
    definition: Definition,
}

fn checkpoint_assets(definition: &Definition) -> Result<BTreeSet<ContentDigest>> {
    if !matches!(definition.start, Start::Checkpoint { .. }) {
        return Err(Error::Integrity(
            "checkpoint archive requires captured state".into(),
        ));
    }
    let mut assets = BTreeSet::new();
    collect(definition, &mut assets)?;
    if assets.len() > MAX_OBJECTS {
        return Err(Error::Integrity(
            "checkpoint has too many binary objects".into(),
        ));
    }
    Ok(assets)
}

/// Plan a checkpoint file with all runtime, machine and captured-state
/// binaries; `Export::write_to` streams it.
pub fn checkpoint_export(
    definition: &Definition,
    store: &ContentStore,
    options: &Options,
) -> Result<Export> {
    let assets = checkpoint_assets(definition)?;
    let manifest = serde_json::to_vec(&CheckpointManifest {
        format: "seedbox-checkpoint-v1".into(),
        sha256: ContentDigest::of(&serde_json::to_vec(definition)?),
        definition: definition.clone(),
    })?;
    Export::new(manifest, assets, store, options)
}

/// Save a checkpoint with all runtime, machine and captured-state binaries.
pub fn export_checkpoint(
    definition: &Definition,
    store: &ContentStore,
    output: impl Write,
    options: &Options,
) -> Result<()> {
    checkpoint_export(definition, store, options)?.write_to(store, output, options)
}

/// A checkpoint file read and validated, its objects written to unnamed files
/// in the destination store. Reading takes as long as the transfer; publishing
/// only renames each file into place, or verifies an object already present.
pub struct StagedCheckpoint {
    definition: Definition,
    staging: Staging,
}

impl StagedCheckpoint {
    /// Name every object in the store it was read into and return the
    /// definition. A failed publication may leave verified objects (owned
    /// ones, in a store that owns objects, until the next reclamation), but
    /// no resource is registered here.
    pub fn publish(self, options: &Options) -> Result<Definition> {
        self.staging.publish(options)?;
        Ok(self.definition)
    }
}

/// Validate the entire archive, naming nothing in `store`. Duplicate,
/// undeclared, missing, corrupt and non-regular entries are errors. Each
/// object is streamed into an unnamed file in the store, never extracted by
/// path; a failed read removes those files.
pub fn read_checkpoint(
    input: impl Read,
    store: &ContentStore,
    options: &Options,
) -> Result<StagedCheckpoint> {
    let (definition, staging) = import_payload(input, store, options, |bytes| {
        let manifest: CheckpointManifest = serde_json::from_slice(bytes)?;
        if manifest.format != "seedbox-checkpoint-v1"
            || ContentDigest::of(&serde_json::to_vec(&manifest.definition)?) != manifest.sha256
        {
            return Err(Error::Integrity(
                "unsupported checkpoint format or manifest checksum mismatch".into(),
            ));
        }
        let assets = checkpoint_assets(&manifest.definition)?;
        Ok((manifest.definition, assets.clone(), assets))
    })?;
    Ok(StagedCheckpoint {
        definition,
        staging,
    })
}

/// Validate and restore checkpoint binaries into a content store: the whole
/// archive is validated before any object is published.
/// Returns independent inputs for a new submission; never registers a resource.
pub fn import_checkpoint(
    input: impl Read,
    store: &ContentStore,
    options: &Options,
) -> Result<Definition> {
    read_checkpoint(input, store, options)?.publish(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::{ExecutionProfile, SemanticParameters, WitnessMode};
    use seedbox_spec::definition::*;
    use std::io::Seek;

    fn fixture(store: &ContentStore) -> Definition {
        let binary = store.put(b"guest-binary").unwrap();
        let asset = Asset(format!("sha256:{}", binary.hex()));
        let profile = ExecutionProfile {
            backend: "archive-test".into(),
            witness_mode: WitnessMode::Exits,
            semantic_parameters: SemanticParameters::new(),
        };
        Definition {
            architecture: Architecture::X86_64,
            seed: 7,
            clock: Clock {
                epoch_seconds: 86400,
            },
            runtime: Runtime {
                execution: serde_json::to_value(profile).unwrap(),
            },
            machines: BTreeMap::new(),
            oracle: Machine {
                image: None,
                name: None,
                boot_archive: asset,
                memory_bytes: 16 * 1024 * 1024,
                process: Process {
                    argv: vec!["/test".into()],
                    environment: BTreeMap::new(),
                    working_directory: "/".into(),
                    user: "0:0".into(),
                },
                volumes: BTreeMap::new(),
                anonymous_volumes: Vec::new(),
                allow_crashes: false,
            },
            network: seedbox_spec::Network {
                name: "network".into(),
                latency_ns: 1000,
                jitter_ns: 0,
                bandwidth_bps: None,
                queue_bound_ns: None,
                links: Vec::new(),
            },
            simulator: Simulator {
                quantum_ns: std::num::NonZeroU64::new(1_000_000).unwrap(),
                progress_budget: std::num::NonZeroU32::new(10_000).unwrap().into(),
                schedule: Default::default(),
                disk: Default::default(),
                oracle_control: false,
            },
            start: Start::Fresh,
            overrides: Vec::new(),
        }
    }
    /// A checkpoint definition whose captured state is `ram`.
    fn checkpoint(store: &ContentStore, ram: &[u8]) -> Definition {
        let mut definition = fixture(store);
        let state = store.put(ram).unwrap();
        definition.start = Start::Checkpoint {
            manifest: serde_json::json!({"state":{"world":{"input_program":{"inputs":[],"next":0,"admissions":[],"rejections":[]}}}, "ram":{"artifact":"asset:ram", "sha256":state.hex()}}),
            assets: BTreeMap::from([("ram".into(), Asset(format!("sha256:{}", state.hex())))]),
        };
        definition
    }
    fn encode(definition: &Definition, store: &ContentStore) -> Vec<u8> {
        let mut bytes = Vec::new();
        export_checkpoint(definition, store, &mut bytes, &Options::default()).unwrap();
        bytes
    }
    fn entries(bytes: &[u8]) -> Vec<(String, tar::EntryType, Vec<u8>)> {
        tar::Archive::new(bytes)
            .entries()
            .unwrap()
            .raw(true)
            .map(|entry| {
                let mut entry = entry.unwrap();
                let name = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
                let kind = entry.header().entry_type();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                (name, kind, bytes)
            })
            .collect()
    }
    fn pack(entries: &[(String, tar::EntryType, Vec<u8>)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, kind, bytes) in entries {
            let mut header = tar::Header::new_ustar();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o600);
            header.set_entry_type(*kind);
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            builder.append(&header, bytes.as_slice()).unwrap();
        }
        builder.into_inner().unwrap()
    }
    /// Every file in a store's object directory: objects and staged files.
    fn files(root: &std::path::Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(root.join("sha256"))
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
    #[test]
    fn checkpoint_file_survives_source_deletion_and_rejects_missing_or_corrupt_state() {
        let source = tempfile::tempdir().unwrap();
        let store = ContentStore::new(source.path());
        let definition = checkpoint(&store, b"checkpoint RAM and coordinator state");
        let state = store.put(b"checkpoint RAM and coordinator state").unwrap();
        let bytes = encode(&definition, &store);
        drop(store);
        drop(source);
        let destination = tempfile::tempdir().unwrap();
        let store = ContentStore::new(destination.path());
        let restored = import_checkpoint(bytes.as_slice(), &store, &Options::default()).unwrap();
        assert_eq!(restored, definition);
        assert_eq!(
            store.read(&state).unwrap(),
            b"checkpoint RAM and coordinator state"
        );
        for digest in checkpoint_assets(&restored).unwrap() {
            store.verify(&digest).unwrap();
        }
        assert_eq!(encode(&restored, &store), bytes);
        let mut files = entries(&bytes);
        files[1].2[0] ^= 1;
        assert!(import_checkpoint(pack(&files).as_slice(), &store, &Options::default()).is_err());
        assert!(
            import_checkpoint(pack(&files[..1]).as_slice(), &store, &Options::default()).is_err()
        );
        let mut cold = restored;
        cold.start = Start::Fresh;
        assert!(export_checkpoint(&cold, &store, Vec::new(), &Options::default()).is_err());
    }

    #[test]
    fn rejects_corruption_duplicates_unsafe_types_paths_and_missing_objects() {
        let directory = tempfile::tempdir().unwrap();
        let store = ContentStore::new(directory.path());
        let definition = checkpoint(&store, b"checkpoint-memory");
        let bytes = encode(&definition, &store);
        let original = entries(&bytes);
        let mut cases = Vec::new();
        let mut corrupt = original.clone();
        corrupt[1].2[0] ^= 1;
        cases.push(corrupt);
        let mut duplicate = original.clone();
        duplicate.push(duplicate[1].clone());
        cases.push(duplicate);
        let mut metadata = original.clone();
        let text = String::from_utf8(metadata[0].2.clone()).unwrap();
        assert!(text.contains("\"/test\""));
        metadata[0].2 = text.replace("\"/test\"", "\"/tesu\"").into_bytes();
        cases.push(metadata);
        // Missing every object, and missing one after another was staged.
        cases.push(original[..1].to_vec());
        assert_eq!(original.len(), 3);
        cases.push(original[..2].to_vec());
        for name in [
            "../outside",
            "/tmp/outside",
            "objects/../outside",
            "simulation.json",
            "objects/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        ] {
            let mut unsafe_entry = original.clone();
            unsafe_entry[1].0 = name.into();
            cases.push(unsafe_entry);
        }
        for kind in [
            tar::EntryType::Symlink,
            tar::EntryType::Link,
            tar::EntryType::Directory,
            tar::EntryType::XHeader,
            tar::EntryType::GNULongName,
        ] {
            let mut unsafe_entry = original.clone();
            unsafe_entry[1].1 = kind;
            cases.push(unsafe_entry);
        }
        for case in cases {
            let destination = tempfile::tempdir().unwrap();
            let store = ContentStore::new(destination.path());
            assert!(
                import_checkpoint(pack(&case).as_slice(), &store, &Options::default()).is_err()
            );
            assert_eq!(
                files(destination.path()),
                Vec::<String>::new(),
                "invalid archive left objects or staged files"
            );
        }
        // A bad end block is found only after every object has been staged.
        let mut trailer = bytes.clone();
        trailer.push(1);
        for case in [trailer.as_slice(), &bytes[..bytes.len() - 513]] {
            let destination = tempfile::tempdir().unwrap();
            let store = ContentStore::new(destination.path());
            assert!(import_checkpoint(case, &store, &Options::default()).is_err());
            assert_eq!(
                files(destination.path()),
                Vec::<String>::new(),
                "a rejected end block left objects or staged files"
            );
        }
    }

    #[test]
    fn import_names_each_object_once_and_never_repairs_an_existing_corrupt_one() {
        let source = tempfile::tempdir().unwrap();
        let store = ContentStore::new(source.path());
        let definition = checkpoint(&store, b"checkpoint-memory");
        let bytes = encode(&definition, &store);
        let mut objects: Vec<String> = checkpoint_assets(&definition)
            .unwrap()
            .iter()
            .map(|digest| digest.hex().to_owned())
            .collect();
        objects.sort();
        let destination = tempfile::tempdir().unwrap();
        let owned = destination.path().join("owned");
        let target = ContentStore::new(destination.path()).with_owned_objects(&owned);
        import_checkpoint(bytes.as_slice(), &target, &Options::default()).unwrap();
        // Exactly the objects, with no staged file left beside them, owned
        // because the store did not hold them before.
        assert_eq!(files(&owned), objects);
        assert_eq!(files(destination.path()), Vec::<String>::new());
        assert_eq!(
            target.owned_objects().unwrap(),
            checkpoint_assets(&definition).unwrap()
        );

        let state = ContentDigest::of(b"checkpoint-memory");
        let destination = tempfile::tempdir().unwrap();
        ContentStore::new(destination.path())
            .put(b"checkpoint-memory")
            .unwrap();
        std::fs::write(
            destination.path().join("sha256").join(state.hex()),
            b"checkpoint-memorx",
        )
        .unwrap();
        // A fresh store has no stamp to trust, so it hashes the same-length
        // corruption even where the rewrite left the timestamps unchanged.
        let target = ContentStore::new(destination.path());
        assert!(import_checkpoint(bytes.as_slice(), &target, &Options::default()).is_err());
        assert_eq!(
            std::fs::read(destination.path().join("sha256").join(state.hex())).unwrap(),
            b"checkpoint-memorx"
        );
        assert!(files(destination.path())
            .iter()
            .all(|name| ContentDigest::try_from(name.clone()).is_ok()));
    }

    #[test]
    fn enforces_wire_metadata_object_count_and_cancellation_bounds() {
        let directory = tempfile::tempdir().unwrap();
        let store = ContentStore::new(directory.path());
        let mut definition = checkpoint(&store, b"checkpoint-memory");
        let bytes = encode(&definition, &store);
        let exact = Options {
            max_bytes: bytes.len() as u64,
            ..Default::default()
        };
        import_checkpoint(bytes.as_slice(), &store, &exact).unwrap();
        export_checkpoint(&definition, &store, Vec::new(), &exact).unwrap();
        let short = Options {
            max_bytes: bytes.len() as u64 - 1,
            ..Default::default()
        };
        assert!(import_checkpoint(bytes.as_slice(), &store, &short).is_err());
        assert!(export_checkpoint(&definition, &store, Vec::new(), &short).is_err());
        // Writing holds to its own limit, not only the one planned with.
        let planned = checkpoint_export(&definition, &store, &exact).unwrap();
        let mut written = Vec::new();
        assert!(planned.write_to(&store, &mut written, &short).is_err());
        assert!(written.is_empty());
        let cancelled = Options::default();
        cancelled.cancellation.cancel();
        assert!(import_checkpoint(bytes.as_slice(), &store, &cancelled).is_err());
        assert!(export_checkpoint(&definition, &store, Vec::new(), &cancelled).is_err());
        definition
            .oracle
            .process
            .environment
            .insert("OVERSIZED".into(), "a".repeat(MAX_MANIFEST_BYTES as usize));
        assert!(export_checkpoint(&definition, &store, Vec::new(), &Options::default()).is_err());
        definition.oracle.process.environment.clear();
        definition.start = Start::Checkpoint {
            manifest: serde_json::json!({"state":{"world":{"input_program":{"inputs":[],"next":0,"admissions":[],"rejections":[]}}}}),
            assets: (0..=MAX_OBJECTS)
                .map(|index| {
                    (
                        index.to_string(),
                        Asset(format!(
                            "sha256:{}",
                            ContentDigest::of(index.to_string().as_bytes()).hex()
                        )),
                    )
                })
                .collect(),
        };
        assert!(checkpoint_assets(&definition).is_err());
    }

    #[test]
    fn streamed_file_has_its_planned_length_and_a_changed_object_ends_it_short() {
        let directory = tempfile::tempdir().unwrap();
        let store = ContentStore::new(directory.path());
        let definition = checkpoint(&store, b"checkpoint-memory");
        let export = checkpoint_export(&definition, &store, &Options::default()).unwrap();
        let mut bytes = Vec::new();
        export
            .write_to(&store, &mut bytes, &Options::default())
            .unwrap();
        assert_eq!(bytes.len() as u64, export.size());
        // The entries tar's own builder writes for the same files.
        assert_eq!(pack(&entries(&bytes)), bytes);
        let state = directory
            .path()
            .join("sha256")
            .join(ContentDigest::of(b"checkpoint-memory").hex());
        for changed in [&b"checkpoint-memorx"[..], b"checkpoint-memory, longer"] {
            let export = checkpoint_export(&definition, &store, &Options::default()).unwrap();
            if changed.len() == b"checkpoint-memory".len() {
                crate::test_support::rewrite_in_place(&state, changed);
            } else {
                std::fs::write(&state, changed).unwrap();
            }
            let mut bytes = Vec::new();
            assert!(export
                .write_to(&store, &mut bytes, &Options::default())
                .is_err());
            assert!((bytes.len() as u64) < export.size());
            std::fs::write(&state, b"checkpoint-memory").unwrap();
        }
    }

    #[test]
    fn large_binary_closure_is_disk_spooled_with_bounded_reads_and_midstream_cancellation() {
        struct BoundedReader {
            file: std::fs::File,
            cancellation: Option<crate::execution::CancellationToken>,
            bytes: u64,
        }
        impl Read for BoundedReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                assert!(
                    buffer.len() <= 64 * 1024,
                    "archive attempted an unbounded binary read"
                );
                let count = self.file.read(buffer)?;
                self.bytes += count as u64;
                if self.bytes > 128 * 1024 {
                    if let Some(token) = &self.cancellation {
                        token.cancel();
                    }
                }
                Ok(count)
            }
        }
        let source = tempfile::tempdir().unwrap();
        let store = ContentStore::new(source.path());
        let mut definition = checkpoint(&store, b"checkpoint-memory");
        let large = store
            .put_reader(std::io::repeat(42).take(16 * 1024 * 1024))
            .unwrap();
        definition.oracle.boot_archive = Asset(format!("sha256:{}", large.hex()));
        let mut spool = tempfile::tempfile().unwrap();
        export_checkpoint(&definition, &store, &mut spool, &Options::default()).unwrap();
        spool.rewind().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let target = ContentStore::new(destination.path());
        import_checkpoint(
            BoundedReader {
                file: spool.try_clone().unwrap(),
                cancellation: None,
                bytes: 0,
            },
            &target,
            &Options::default(),
        )
        .unwrap();
        target.verify(&large).unwrap();
        spool.rewind().unwrap();
        let cancelled = Options::default();
        let destination = tempfile::tempdir().unwrap();
        let target = ContentStore::new(destination.path());
        assert!(import_checkpoint(
            BoundedReader {
                file: spool,
                cancellation: Some(cancelled.cancellation.clone()),
                bytes: 0
            },
            &target,
            &cancelled
        )
        .is_err());
        assert_eq!(files(destination.path()), Vec::<String>::new());
    }
}
