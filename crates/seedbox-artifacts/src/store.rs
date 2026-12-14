//! Verified local content store. A digest alone is never proof of retention.

use crate::{limits::read_bounded, Context, Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{self, Read, Seek, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ContentDigest(String);

impl ContentDigest {
    pub fn of(bytes: &[u8]) -> Self {
        Self(hex::encode(Sha256::digest(bytes)))
    }
    /// The digest of everything fed to a streaming hasher.
    pub fn finish(hash: Sha256) -> Self {
        Self(hex::encode(hash.finalize()))
    }
    pub fn hex(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ContentDigest {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err(Error::Integrity(
                "expected a lowercase SHA-256 digest".into(),
            ));
        }
        Ok(Self(value))
    }
}
impl From<ContentDigest> for String {
    fn from(value: ContentDigest) -> Self {
        value.0
    }
}

#[derive(Clone, Debug)]
pub struct ContentStore {
    root: PathBuf,
    evidence_root: Option<PathBuf>,
    /// Objects this process hashed, with the file identity they had then.
    /// Clones share it, so concurrent users verify each object once.
    verified: Arc<Mutex<HashMap<ContentDigest, Stamp>>>,
    /// Executables this process materialized, by path, with the file
    /// identity each had then. Clones share it.
    executables: Arc<Mutex<HashMap<PathBuf, Stamp>>>,
    /// Cache objects this process created for its resources, if it reclaims
    /// them. Ownership lives only in this process: after a crash or any other
    /// exit, the objects stay as ordinary cache content. Clones share it, and
    /// its lock orders every publication into the cache against reclamation.
    owned: Option<Arc<Mutex<BTreeSet<ContentDigest>>>>,
}

type OwnedGuard<'a> = std::sync::MutexGuard<'a, BTreeSet<ContentDigest>>;

/// File identity and metadata used to invalidate cached verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    fn of(file: &fs::File) -> io::Result<Self> {
        Ok(Self::of_metadata(&file.metadata()?))
    }
    fn of_metadata(m: &fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }
    /// The same file, with the same length and modification time. Unlike
    /// equality this ignores ctime, which links and mode changes update.
    fn same_unmodified_file(&self, other: &Self) -> bool {
        (self.dev, self.ino, self.len, self.mtime) == (other.dev, other.ino, other.len, other.mtime)
    }
}

/// An object written into the store's directory and hashed, not yet named.
/// Dropping it removes the file.
pub(crate) struct Staged {
    path: tempfile::TempPath,
    digest: ContentDigest,
    /// The file as it was when hashed.
    stamp: Stamp,
    durable: bool,
    owned: bool,
}

impl Staged {
    pub(crate) fn digest(&self) -> &ContentDigest {
        &self.digest
    }
}

impl ContentStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            evidence_root: None,
            verified: Arc::default(),
            executables: Arc::default(),
            owned: None,
        }
    }

    /// Let `*_owned` calls create objects this process may reclaim. Without
    /// it they are ordinary cache objects.
    pub fn with_owned_objects(self) -> Self {
        Self {
            owned: Some(Arc::default()),
            ..self
        }
    }

    /// Owned objects that have been neither reclaimed nor reused as cache inputs.
    pub fn owned_objects(&self) -> BTreeSet<ContentDigest> {
        self.owned_lock()
            .map(|objects| objects.clone())
            .unwrap_or_default()
    }

    /// Remove every owned object not in `keep`. Callers must exclude
    /// concurrent work that has created an owned object it has not yet
    /// recorded a reference to. Returns the removed digests.
    pub fn reclaim_owned(&self, keep: &BTreeSet<ContentDigest>) -> Result<Vec<ContentDigest>> {
        let Some(mut objects) = self.owned_lock() else {
            return Ok(Vec::new());
        };
        let unreferenced: Vec<_> = objects.difference(keep).cloned().collect();
        for digest in &unreferenced {
            remove_if_present(&self.path(digest))?;
            self.forget(digest);
            objects.remove(digest);
        }
        Ok(unreferenced)
    }

    fn owned_lock(&self) -> Option<OwnedGuard<'_>> {
        self.owned
            .as_ref()
            .map(|owned| owned.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// An ordinary put reuses this object as a cache input: it is no longer
    /// owned.
    fn adopt(objects: Option<&mut OwnedGuard<'_>>, digest: &ContentDigest) {
        if let Some(objects) = objects {
            objects.remove(digest);
        }
    }

    /// Keep immutable inputs in a reusable cache while run identities and logs
    /// written through `put_unsynced` belong to one disposable server session.
    pub fn with_ephemeral_evidence(
        cache: impl Into<PathBuf>,
        evidence: impl Into<PathBuf>,
    ) -> Self {
        Self {
            evidence_root: Some(evidence.into()),
            ..Self::new(cache)
        }
    }

    fn path(&self, digest: &ContentDigest) -> PathBuf {
        self.root.join("sha256").join(digest.hex())
    }

    fn object_path(&self, digest: &ContentDigest) -> PathBuf {
        let cached = self.path(digest);
        if cached.exists() {
            return cached;
        }
        if let Some(root) = &self.evidence_root {
            let path = root.join("sha256").join(digest.hex());
            if path.exists() {
                return path;
            }
        }
        cached
    }

    pub fn put(&self, bytes: &[u8]) -> Result<ContentDigest> {
        self.put_reader(bytes)
    }

    /// Retain arbitrarily large artifacts with a bounded 64 KiB transfer buffer.
    pub fn put_reader(&self, reader: impl Read) -> Result<ContentDigest> {
        self.put_reader_with(reader, true)
    }

    /// `put_reader` for an object that belongs to a resource rather than to the
    /// reusable cache. A new object becomes owned and `reclaim_owned` may remove
    /// it, so callers exclude reclamation until a reference names it; an object
    /// already present is unchanged.
    pub fn put_reader_owned(&self, mut reader: impl Read) -> Result<ContentDigest> {
        self.put_reader_observed(&mut reader, true, true, &mut |_| Ok(()))
    }

    /// Retain a run's own evidence (identity, logs) without syncing it. A host
    /// crash can lose such an object, and a record that names it then fails
    /// verification as an integrity error; it is never silently wrong. Putting
    /// the same bytes unsynced again replaces such an object. Inputs
    /// that later runs replay from keep using the synced `put*` calls. With
    /// `with_ephemeral_evidence`, these objects live only in the session store.
    /// Stream session-owned evidence without promoting it into the binary cache.
    pub fn put_reader_unsynced(&self, reader: impl Read) -> Result<ContentDigest> {
        self.put_reader_with(reader, false)
    }

    pub fn put_unsynced(&self, bytes: &[u8]) -> Result<ContentDigest> {
        self.put_reader_with(bytes, false)
    }

    /// `put_unsynced` for a file.
    pub fn put_file_unsynced(&self, path: &Path) -> Result<ContentDigest> {
        self.put_reader_with(fs::File::open(path)?, false)
    }

    fn put_reader_with(&self, mut reader: impl Read, durable: bool) -> Result<ContentDigest> {
        self.put_reader_observed(&mut reader, durable, false, &mut |_| Ok(()))
    }

    fn put_reader_observed(
        &self,
        reader: &mut impl Read,
        durable: bool,
        owned: bool,
        progress: &mut impl FnMut(u64) -> io::Result<()>,
    ) -> Result<ContentDigest> {
        let staged = self.stage_observed(reader, durable, owned, progress)?;
        self.publish_observed(staged, progress)
    }

    /// Where an object of this durability is written.
    fn directory(&self, durable: bool) -> PathBuf {
        let root = if durable {
            &self.root
        } else {
            self.evidence_root.as_ref().unwrap_or(&self.root)
        };
        root.join("sha256")
    }

    /// Write and hash `reader` into the directory its object will live in,
    /// without naming it: `publish` does that with a rename. A durable object
    /// is synced here. Dropping the result removes the file.
    pub(crate) fn stage(
        &self,
        reader: &mut impl Read,
        durable: bool,
        owned: bool,
    ) -> Result<Staged> {
        self.stage_observed(reader, durable, owned, &mut |_| Ok(()))
    }

    fn stage_observed(
        &self,
        reader: &mut impl Read,
        durable: bool,
        owned: bool,
        progress: &mut impl FnMut(u64) -> io::Result<()>,
    ) -> Result<Staged> {
        progress(0)?;
        let directory = self.directory(durable);
        fs::create_dir_all(&directory)?;
        let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
        let digest = transfer_observed(reader, &mut temp, progress)?;
        if durable {
            temp.as_file().sync_all()?;
        }
        let stamp = Stamp::of(temp.as_file())?;
        // Closed, so a caller can hold many staged objects at once.
        Ok(Staged {
            path: temp.into_temp_path(),
            digest,
            stamp,
            durable,
            owned,
        })
    }

    /// Name a staged object. A durable object already present is verified
    /// instead, never repaired; an unsynced one that fails verification (a
    /// host crash can leave it short) is replaced by the staged bytes.
    pub(crate) fn publish(&self, staged: Staged) -> Result<ContentDigest> {
        self.publish_observed(staged, &mut |_| Ok(()))
    }

    fn publish_observed(
        &self,
        staged: Staged,
        progress: &mut impl FnMut(u64) -> io::Result<()>,
    ) -> Result<ContentDigest> {
        progress(0)?;
        let Staged {
            path: temp,
            digest,
            stamp,
            durable,
            owned,
        } = staged;
        let path = self.directory(durable).join(digest.hex());
        // Naming a cache object and reclaiming one are ordered by this lock.
        let mut objects = if durable || self.evidence_root.is_none() {
            self.owned_lock()
        } else {
            None
        };
        // Only a new object becomes owned; an existing one keeps its role.
        let claim = owned && objects.is_some() && !path.exists();
        if !owned {
            Self::adopt(objects.as_mut(), &digest);
        }
        let published = match temp.persist_noclobber(&path) {
            Ok(()) => true,
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                // A host crash can leave an unsynced object named but short.
                // These bytes hash to the digest, so put them in its place.
                if !durable && self.verify(&digest).is_err() {
                    e.path.persist(&path).map_err(|e| e.error)?;
                }
                false
            }
            Err(e) => return Err(e.error.into()),
        };
        if let (true, true, Some(objects)) = (claim, published, objects.as_mut()) {
            objects.insert(digest.clone());
        }
        drop(objects);
        // A new object holds the bytes that were hashed as they were staged:
        // trust it, as long as only the rename changed it (its ctime), rather
        // than reading it back. Only when it is the file reads are served
        // from: an evidence object shadowed by a cache one is verified through
        // the cache one. Verify an existing entry; never repair corruption
        // implicitly.
        if published && path == self.object_path(&digest) {
            let named = Stamp::of_metadata(&fs::metadata(&path)?);
            if named.same_unmodified_file(&stamp) {
                self.lock().insert(digest.clone(), named);
                progress(0)?;
                return Ok(digest);
            }
        }
        self.verify_observed(&digest, progress)?;
        Ok(digest)
    }

    /// Like `put_reader`, but an object already in the store is only read:
    /// the file is hashed first, so retaining the same engine, kernel or image
    /// again never rewrites and syncs a second copy of it.
    pub fn put_file(&self, path: &Path) -> Result<ContentDigest> {
        self.put_file_observed(path, &mut |_| Ok(()))
    }

    /// Retain a file with cooperative observation of every hash/copy/verification
    /// pass. The callback receives bytes processed (not logical file offsets),
    /// at most 64 KiB per call, and zero at phase boundaries/cache hits.
    /// Returning an error stops work and removes any unpublished temporary file.
    /// Completed immutable objects may remain; synchronous filesystem calls are
    /// not interruptible, so cancellation is checked before/after those calls.
    pub fn put_file_observed(
        &self,
        path: &Path,
        progress: &mut impl FnMut(u64) -> io::Result<()>,
    ) -> Result<ContentDigest> {
        self.put_file_with(path, progress)
    }

    /// `put_file_observed` for a file another process named, as an object that
    /// belongs to a resource (`put_reader_owned`): it must have `length` bytes,
    /// when given, and hash to `expected`. Its bytes are read once, hashed as
    /// they are copied into the store, and checked before anything is
    /// published; an object already there is verified instead.
    pub fn put_file_owned_named(
        &self,
        path: &Path,
        expected: &ContentDigest,
        length: Option<u64>,
        progress: &mut impl FnMut(u64) -> io::Result<()>,
    ) -> Result<()> {
        progress(0)?;
        let mut file = fs::File::open(path)?;
        if let Some(length) = length {
            if file.metadata()?.len() != length {
                return Err(Error::Integrity(format!(
                    "{}: length differs from its recorded length",
                    path.display()
                )));
            }
        }
        let staged = self.stage_observed(&mut file, true, true, progress)?;
        // Checked on the bytes copied, so a file that changes meanwhile is
        // refused rather than named.
        if staged.digest != *expected {
            return Err(Error::Integrity(format!(
                "{}: content differs from its recorded digest",
                path.display()
            )));
        }
        self.publish_observed(staged, progress)?;
        Ok(())
    }

    /// `put_file_observed` for a file the caller already opened, hashed and
    /// copied from its start through this descriptor, so a caller can check
    /// the file it hashed kept its identity.
    pub fn put_open_file_observed(
        &self,
        file: &mut fs::File,
        progress: &mut impl FnMut(u64) -> io::Result<()>,
    ) -> Result<ContentDigest> {
        progress(0)?;
        file.seek(io::SeekFrom::Start(0))?;
        self.put_opened(file, progress)
    }

    /// Reuse the cache object `digest` as an ordinary put of the same bytes
    /// would, without reading those bytes from their source. If the cache
    /// holds it (a session evidence copy does not count), it stops being
    /// owned, is verified, and this returns true; a corrupt object is an
    /// integrity error. If the cache lacks it, this returns false and the
    /// caller puts the bytes.
    pub fn reuse_cached(&self, digest: &ContentDigest) -> Result<bool> {
        let existing = {
            // Looking the object up and adopting it are one step against
            // owned publication and reclamation.
            let mut objects = self.owned_lock();
            let existing = fs::File::open(self.path(digest));
            if existing.is_ok() {
                Self::adopt(objects.as_mut(), digest);
            }
            existing
        };
        let Ok(existing) = existing else {
            return Ok(false);
        };
        if self.trusted(digest, &existing)?.is_none() {
            self.verify(digest)?;
        }
        Ok(true)
    }

    fn put_file_with(
        &self,
        path: &Path,
        progress: &mut impl FnMut(u64) -> io::Result<()>,
    ) -> Result<ContentDigest> {
        progress(0)?;
        let mut file = fs::File::open(path)?;
        self.put_opened(&mut file, progress)
    }

    fn put_opened(
        &self,
        file: &mut fs::File,
        progress: &mut impl FnMut(u64) -> io::Result<()>,
    ) -> Result<ContentDigest> {
        // External files can be rewritten or have their inode reused without
        // changing a coarse filesystem timestamp. Read their bytes each time.
        let digest = transfer_observed(file, &mut io::sink(), progress)?;
        progress(0)?;
        let existing = {
            let mut objects = self.owned_lock();
            Self::adopt(objects.as_mut(), &digest);
            fs::File::open(self.path(&digest))
        };
        if let Ok(existing) = existing {
            // Verify the existing entry; never repair corruption implicitly.
            if self.trusted(&digest, &existing)?.is_none() {
                self.verify_observed(&digest, progress)?;
            }
            return Ok(digest);
        }
        file.seek(io::SeekFrom::Start(0))?;
        self.put_reader_observed(file, true, false, progress)
    }

    /// The object a named record points at, if the record exists and is
    /// well formed. Records name slow derivations, such as an exported image
    /// filesystem; the object they point at is verified when it is read.
    pub fn record(&self, name: &ContentDigest) -> Option<ContentDigest> {
        let text = fs::read_to_string(self.root.join("records").join(name.hex())).ok()?;
        ContentDigest::try_from(text).ok()
    }

    /// Point a named record at an object. Records are not synced: after a
    /// host crash a record is at worst missing or unreadable, which is a miss.
    pub fn set_record(&self, name: &ContentDigest, target: &ContentDigest) -> Result<()> {
        let directory = self.root.join("records");
        fs::create_dir_all(&directory)?;
        let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
        temp.write_all(target.hex().as_bytes())?;
        temp.persist(directory.join(name.hex()))
            .map_err(|e| e.error)?;
        Ok(())
    }

    pub fn read(&self, digest: &ContentDigest) -> Result<Vec<u8>> {
        // Convenience for small metadata only. File artifacts must use copy_to
        // or materialize; don't accidentally allocate a guest image in RAM.
        const LIMIT: u64 = 8 * 1024 * 1024;
        let bytes = read_bounded(self.open(digest)?, LIMIT, "artifact").map_err(|e| {
            e.or_too_large(|message| {
                Error::Integrity(format!(
                    "{message} metadata read limit; use copy_to/materialize"
                ))
            })
        })?;
        if ContentDigest::of(&bytes) != *digest {
            return Err(Error::Integrity(format!("hash mismatch: {}", digest.hex())));
        }
        Ok(bytes)
    }

    /// Size of a regular retained object, for bounded streaming containers.
    pub fn size(&self, digest: &ContentDigest) -> Result<u64> {
        let metadata = fs::symlink_metadata(self.object_path(digest))
            .context(Error::Integrity, digest.hex())?;
        if !metadata.is_file() {
            return Err(Error::Integrity(format!(
                "{}: object is not a regular file",
                digest.hex()
            )));
        }
        Ok(metadata.len())
    }

    /// The first `length` bytes of a verified object, such as a format
    /// signature, without copying or holding the rest of a large artifact.
    pub fn read_prefix(&self, digest: &ContentDigest, length: u64) -> Result<Vec<u8>> {
        self.verify(digest)?;
        let mut prefix = Vec::new();
        self.open(digest)?.take(length).read_to_end(&mut prefix)?;
        Ok(prefix)
    }

    fn open(&self, digest: &ContentDigest) -> Result<fs::File> {
        fs::File::open(self.object_path(digest)).context(Error::Integrity, digest.hex())
    }

    /// The length of the cache object with this digest, if the cache holds
    /// one. Session evidence does not count: an object only there is not kept
    /// past the session. Only absence is `None`; any other failure to look is
    /// an error.
    pub fn cached_length(&self, digest: &ContentDigest) -> Result<Option<u64>> {
        match fs::symlink_metadata(self.path(digest)) {
            Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
            Ok(_) => Err(Error::Integrity(format!(
                "{}: object is not a regular file",
                digest.hex()
            ))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Reuse a verification only while the retained file's identity and metadata
    /// match the bytes this process hashed. A changed stamp forces a fresh hash.
    pub fn verify(&self, digest: &ContentDigest) -> Result<()> {
        self.verify_observed(digest, &mut |_| Ok(()))
    }

    /// `verify`, observing the bytes it hashes as `put_file_observed` does.
    pub fn verify_observed(
        &self,
        digest: &ContentDigest,
        progress: &mut impl FnMut(u64) -> io::Result<()>,
    ) -> Result<()> {
        progress(0)?;
        let mut file = self.open(digest)?;
        if self.trusted(digest, &file)?.is_some() {
            return Ok(());
        }
        let before = Stamp::of(&file)?;
        let actual = transfer_observed(&mut file, &mut io::sink(), progress)?;
        if actual != *digest {
            self.forget(digest);
            return Err(Error::Integrity(format!("hash mismatch: {}", digest.hex())));
        }
        if Stamp::of(&file)? == before {
            self.lock().insert(digest.clone(), before);
        }
        Ok(())
    }

    /// Streams into a caller-owned destination. Publish that destination only
    /// after this returns Ok: corruption is detected after the final byte.
    ///
    /// An object this process already hashed, unchanged since, is copied
    /// without hashing again; one that changes while it is copied is an error.
    pub fn copy_to(&self, digest: &ContentDigest, output: &mut impl Write) -> Result<()> {
        let mut file = self.open(digest)?;
        if let Some(stamp) = self.trusted(digest, &file)? {
            let copied = copy(&mut file, output)?;
            if copied == stamp.len && Stamp::of(&file)? == stamp {
                return Ok(());
            }
            self.forget(digest);
            return Err(Error::Integrity(format!(
                "{}: object changed while it was copied",
                digest.hex()
            )));
        }
        let before = Stamp::of(&file)?;
        let actual = transfer(&mut file, output)?;
        if actual != *digest {
            self.forget(digest);
            return Err(Error::Integrity(format!("hash mismatch: {}", digest.hex())));
        }
        // Only an object that did not change while it was hashed counts.
        if Stamp::of(&file)? == before {
            self.lock().insert(digest.clone(), before);
        }
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ContentDigest, Stamp>> {
        self.verified.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn forget(&self, digest: &ContentDigest) {
        self.lock().remove(digest);
    }

    /// Whether this process already hashed `file` as `digest`, unchanged since.
    fn trusted(&self, digest: &ContentDigest, file: &fs::File) -> io::Result<Option<Stamp>> {
        let stamp = Stamp::of(file)?;
        Ok((self.lock().get(digest) == Some(&stamp)).then_some(stamp))
    }

    /// Copy verified bytes into `directory`, a private copy its user may
    /// change. An attempt's inputs, which the run only reads, use
    /// [`ContentStore::materialize_input`] instead.
    ///
    /// An object this process already hashed, unchanged since, is cloned
    /// (copy-on-write where the filesystem supports it) or copied without
    /// hashing again. Others stream through the hash as before.
    /// The copy is scratch for one execution, so it is not synced: after a
    /// crash the run is INCOMPLETE and replay materializes from the store.
    pub fn materialize(&self, digest: &ContentDigest, directory: &Path) -> Result<PathBuf> {
        let path = directory.join(digest.hex());
        self.temporary_copy(digest, directory)?
            .persist_noclobber(&path)
            .map_err(|e| e.error)?;
        Ok(path)
    }

    /// `materialize` for an input of one attempt, which the run only reads: a
    /// hard link to the store's own file where `directory` is on its volume,
    /// so every run reads the object through one page cache. A clone or copy
    /// has a page cache of its own, so each run read its inputs (hundreds of
    /// MB of boot archives) from disk again.
    ///
    /// The object is hashed first unless this process already did, unchanged
    /// since. Where it cannot be linked (another volume, a filesystem without
    /// links) or changes meanwhile, this is `materialize`.
    ///
    /// A linked input is the object: nothing may write it or change its mode.
    /// The engine, PV workers and QEMU only open inputs to read them. Remove
    /// an attempt's inputs with [`ContentStore::remove_inputs`] before its
    /// directory, so that this process keeps trusting the objects.
    pub fn materialize_input(&self, digest: &ContentDigest, directory: &Path) -> Result<PathBuf> {
        self.verify(digest)?;
        let path = directory.join(digest.hex());
        fs::create_dir_all(directory)?;
        let source = self.object_path(digest);
        {
            // Held from the stamp check until the new stamp is recorded, so
            // concurrent links do not see each other's ctime change as a write.
            let mut verified = self.lock();
            let file = fs::File::open(&source).context(Error::Integrity, digest.hex())?;
            let stamp = Stamp::of(&file)?;
            if verified.get(digest) == Some(&stamp) {
                match fs::hard_link(&source, &path) {
                    Ok(()) => {
                        // A link changes only the object's ctime and link
                        // count. Stat the link: it must be the file hashed.
                        let linked = Stamp::of_metadata(&fs::metadata(&path)?);
                        if linked.same_unmodified_file(&stamp) {
                            verified.insert(digest.clone(), linked);
                            return Ok(path);
                        }
                        verified.remove(digest);
                        fs::remove_file(&path)?;
                    }
                    Err(error) if unlinkable(&error) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        self.materialize(digest, directory)
    }

    /// Remove the inputs [`ContentStore::materialize_input`] linked into
    /// `directory`, keeping this process's verification of their objects:
    /// removing a link changes only the object's ctime and link count, which
    /// verification would otherwise take for a write and hash the object
    /// again at its next use. Copies and other files stay for the caller to
    /// remove with the directory; a missing directory has nothing to remove.
    pub fn remove_inputs(&self, directory: &Path) -> Result<()> {
        let entries = match fs::read_dir(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let Some(digest) = entry
                .file_name()
                .to_str()
                .and_then(|name| ContentDigest::try_from(name.to_owned()).ok())
            else {
                continue;
            };
            let mut verified = self.lock();
            let Some(stamp) = verified.get(&digest).cloned() else {
                continue;
            };
            let metadata = fs::symlink_metadata(entry.path())?;
            if (metadata.dev(), metadata.ino()) != (stamp.dev, stamp.ino) {
                continue;
            }
            fs::remove_file(entry.path())?;
            match fs::metadata(self.object_path(&digest)) {
                Ok(metadata) if Stamp::of_metadata(&metadata).same_unmodified_file(&stamp) => {
                    verified.insert(digest, Stamp::of_metadata(&metadata));
                }
                _ => {
                    verified.remove(&digest);
                }
            }
        }
        Ok(())
    }

    /// A copy of `digest` in a new temporary file in `directory`.
    fn temporary_copy(
        &self,
        digest: &ContentDigest,
        directory: &Path,
    ) -> Result<tempfile::NamedTempFile> {
        fs::create_dir_all(directory)?;
        let mut temp = tempfile::NamedTempFile::new_in(directory)?;
        let mut source = self.open(digest)?;
        match self.trusted(digest, &source)? {
            Some(stamp) => {
                if !clone_file(&source, &mut temp)? {
                    io::copy(&mut source, temp.as_file_mut())?;
                }
                // Changed while copying: fall back to hashing the bytes.
                if Stamp::of(&source)? != stamp || temp.as_file().metadata()?.len() != stamp.len {
                    self.forget(digest);
                    temp = tempfile::NamedTempFile::new_in(directory)?;
                    self.copy_to(digest, &mut temp)?;
                }
            }
            None => self.copy_to(digest, &mut temp)?,
        }
        Ok(temp)
    }

    /// `materialize` for a file this process (or one it launches) will execute,
    /// such as the retained engine. The write holds [`seedbox_exec::writing`]
    /// from opening the destination until every descriptor to it is closed, so
    /// no concurrent fork can keep a writable copy that makes the first
    /// execution fail with ETXTBSY. Only executables pay the exclusion; guest
    /// inputs are read as bytes and use plain `materialize`.
    ///
    /// The file is published executable (mode 0o500). A digest this process
    /// already materialized into `directory` is not copied again: while that
    /// file is the same file, unchanged since, the call returns it. Executions
    /// only read and execute it, so callers may share one directory between
    /// them. macOS assesses an executable on the first launch of each new
    /// file, which takes over a second for the engine, so a stable file also
    /// keeps later launches fast, where a fresh copy or link per execution
    /// would not.
    ///
    /// A file this process did not materialize, such as one an earlier
    /// server left in a directory that outlives it, is kept when it is a
    /// regular file with mode 0o500, as published here, and its bytes hash
    /// to `digest`; otherwise a fresh copy replaces it.
    pub fn materialize_executable(
        &self,
        digest: &ContentDigest,
        directory: &Path,
    ) -> Result<PathBuf> {
        let path = directory.join(digest.hex());
        // Held throughout, so concurrent calls for one path copy it once.
        let mut materialized = self.executables.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(stamp) = materialized.get(&path) {
            let unchanged = fs::metadata(&path)
                .is_ok_and(|metadata| Stamp::of_metadata(&metadata).same_unmodified_file(stamp));
            if unchanged {
                return Ok(path);
            }
        } else if let Some(stamp) = Self::intact_executable(digest, &path) {
            materialized.insert(path.clone(), stamp);
            return Ok(path);
        }
        // A changed, removed or unknown file is replaced in one rename by a
        // copy already executable, so an execution that holds the path finds
        // the old file or the whole new one: never no file, or one it may not
        // execute.
        {
            let _writing = seedbox_exec::writing();
            let temp = self.temporary_copy(digest, directory)?;
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o500))?;
            temp.persist(&path).map_err(|e| e.error)?;
        }
        materialized.insert(path.clone(), Stamp::of_metadata(&fs::metadata(&path)?));
        Ok(path)
    }

    /// The stamp of the file at `path`, if it is a regular file with exactly
    /// the mode `materialize_executable` publishes (0o500) and its bytes hash
    /// to `digest` without changing while they were hashed. Any other mode
    /// is replaced: `materialize` publishes the same name unexecutable
    /// (0o600) in a directory it shares with this, and a writable copy is
    /// not one this wrote.
    fn intact_executable(digest: &ContentDigest, path: &Path) -> Option<Stamp> {
        // Not a link or a FIFO, which opening would follow or block on.
        if !fs::symlink_metadata(path).ok()?.is_file() {
            return None;
        }
        let mut file = fs::File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o7777 != 0o500 {
            return None;
        }
        let before = Stamp::of_metadata(&metadata);
        let hashed = transfer(&mut file, &mut io::sink()).ok()?;
        (hashed == *digest && Stamp::of(&file).ok()? == before).then_some(before)
    }

    /// Remove each regular file in `directory`, a directory given to
    /// `materialize_executable`, that this wrote and that is not the copy of
    /// an object the cache holds (session evidence does not count): the copy
    /// of a reclaimed object, named by its digest, or a temporary copy a
    /// killed process left (`.tmp*`). Anything else stays. `directory` must
    /// be a directory, not a link to one. Call it only while no execution can
    /// use `directory`.
    pub fn remove_unheld_executables(&self, directory: &Path) -> Result<()> {
        match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(Error::Setup(format!(
                    "{} is not a directory",
                    directory.display()
                )))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        let mut materialized = self.executables.lock().unwrap_or_else(|e| e.into_inner());
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            match ContentDigest::try_from(name.to_owned()) {
                Ok(digest) if self.cached_length(&digest)?.is_some() => continue,
                Ok(_) => {}
                Err(_) if name.starts_with(".tmp") => {}
                Err(_) => continue,
            }
            materialized.remove(&path);
            remove_if_present(&path).context(Error::Setup, path.display())?;
        }
        Ok(())
    }
}

/// Whether a hard link failed because the destination cannot share the
/// object's file: another volume, a filesystem without links, or one that
/// holds no more links to it.
fn unlinkable(error: &io::Error) -> bool {
    // ENOTSUP and EOPNOTSUPP are one value on Linux, two on macOS.
    error.raw_os_error().is_some_and(|code| {
        [
            libc::EXDEV,
            libc::EPERM,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::EMLINK,
        ]
        .contains(&code)
    })
}

/// Whether `path` existed; a missing file is already removed.
fn remove_if_present(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Share `source`'s extents with the empty `temp` (FICLONE). False where the
/// filesystem cannot, such as ext4 or across filesystems.
#[cfg(target_os = "linux")]
fn clone_file(source: &fs::File, temp: &mut tempfile::NamedTempFile) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let destination = temp.as_file().as_raw_fd();
    // SAFETY: both descriptors are open for the duration of the call.
    if unsafe { libc::ioctl(destination, libc::FICLONE, source.as_raw_fd()) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOTTY | libc::ENOSYS) => {
            Ok(false)
        }
        _ => Err(error),
    }
}

/// Replace the empty `temp` with a copy-on-write clone of `source` (APFS
/// `fclonefileat`) under a new temporary name beside it. False where the
/// volume cannot clone or `source` is on another volume.
#[cfg(target_os = "macos")]
fn clone_file(source: &fs::File, temp: &mut tempfile::NamedTempFile) -> io::Result<bool> {
    use std::{
        ffi::CString,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };
    let Some(directory) = temp.path().parent() else {
        return Ok(false);
    };
    let source = source.as_raw_fd();
    // fclonefileat creates its destination, so it cannot fill the open
    // `temp`. A taken name fails with EEXIST and make_in tries another; the
    // clone's name is removed with it unless it is persisted.
    let clone = tempfile::Builder::new().make_in(directory, |path| {
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: the descriptor and the name outlive the call.
        if unsafe { libc::fclonefileat(source, libc::AT_FDCWD, name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        fs::File::open(path).inspect_err(|_| {
            let _ = fs::remove_file(path);
        })
    });
    match clone {
        Ok(clone) => {
            *temp = clone;
            Ok(true)
        }
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EXDEV)) => {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn clone_file(_: &fs::File, _: &mut tempfile::NamedTempFile) -> io::Result<bool> {
    Ok(false)
}

/// `transfer` without the hash, for bytes this process already hashed.
fn copy(input: &mut impl Read, output: &mut impl Write) -> io::Result<u64> {
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0;
    loop {
        let count = match input.read(&mut buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(total);
        }
        output.write_all(&buffer[..count])?;
        total += count as u64;
    }
}

#[cfg(test)]
thread_local! {
    /// Bytes this thread has hashed, so tests can see which calls hash.
    static HASHED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn transfer(input: &mut impl Read, output: &mut impl Write) -> Result<ContentDigest> {
    transfer_observed(input, output, &mut |_| Ok(()))
}

fn transfer_observed(
    input: &mut impl Read,
    output: &mut impl Write,
    progress: &mut impl FnMut(u64) -> io::Result<()>,
) -> Result<ContentDigest> {
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        progress(0)?;
        let count = match input.read(&mut buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        #[cfg(test)]
        HASHED.with(|hashed| hashed.set(hashed.get() + count as u64));
        output.write_all(&buffer[..count])?;
        progress(count as u64)?;
    }
    Ok(ContentDigest::finish(hash))
}

#[cfg(all(test, target_os = "macos"))]
mod clone_tests;
#[cfg(test)]
mod input_tests;
#[cfg(test)]
mod observed_tests;
