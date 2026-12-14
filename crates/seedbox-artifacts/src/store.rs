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
    /// Where objects this process creates for its resources live, if it
    /// reclaims them: `<owned>/sha256/<digest>`, inside the server's session,
    /// so whatever a crashed or killed server owned goes with its session.
    /// Clones share it.
    owned: Option<Arc<Owned>>,
}

#[derive(Debug)]
struct Owned {
    root: PathBuf,
    /// Orders every publication into the cache or the owned store against
    /// reclamation and promotion.
    lock: Mutex<()>,
}

impl Owned {
    fn path(&self, digest: &ContentDigest) -> PathBuf {
        self.root.join("sha256").join(digest.hex())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The digest-named files in the owned store; unfinished writes are not
    /// objects.
    fn objects(&self) -> Result<BTreeSet<ContentDigest>> {
        let entries = match fs::read_dir(self.root.join("sha256")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(e) => return Err(e.into()),
        };
        let mut objects = BTreeSet::new();
        for entry in entries {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if let (Ok(digest), true) =
                (ContentDigest::try_from(name), entry.file_type()?.is_file())
            {
                objects.insert(digest);
            }
        }
        Ok(objects)
    }
}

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

/// What [`ContentStore::intact`] found at a path.
enum Intact {
    /// Bytes that do not hash to the digest.
    Corrupt,
    /// The digest's bytes, with the stamp this process trusts them at, if
    /// the file did not change while it was hashed.
    Holds(Option<Stamp>),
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

    /// Let `*_owned` calls create objects this process may reclaim, in
    /// `<root>/sha256`. Without it they are ordinary cache objects.
    pub fn with_owned_objects(self, root: impl Into<PathBuf>) -> Self {
        Self {
            owned: Some(Arc::new(Owned {
                root: root.into(),
                lock: Mutex::new(()),
            })),
            ..self
        }
    }

    /// Owned objects that have been neither reclaimed nor promoted into the
    /// cache.
    pub fn owned_objects(&self) -> Result<BTreeSet<ContentDigest>> {
        match &self.owned {
            Some(owned) => owned.objects(),
            None => Ok(BTreeSet::new()),
        }
    }

    /// Whether `digest` is an owned object, as opposed to a cache object or
    /// none. Only its absence is `false`.
    pub fn owns(&self, digest: &ContentDigest) -> Result<bool> {
        match &self.owned {
            Some(owned) => self.holds_in(&owned.path(digest)),
            None => Ok(false),
        }
    }

    /// Remove every owned object not in `keep`. Callers must exclude
    /// concurrent work that has created an owned object it has not yet
    /// recorded a reference to. Returns the removed digests.
    pub fn reclaim_owned(&self, keep: &BTreeSet<ContentDigest>) -> Result<Vec<ContentDigest>> {
        let Some(owned) = &self.owned else {
            return Ok(Vec::new());
        };
        let _lock = owned.lock();
        let unreferenced: Vec<_> = owned.objects()?.difference(keep).cloned().collect();
        for digest in &unreferenced {
            remove_if_present(&owned.path(digest))?;
            self.forget(digest);
        }
        Ok(unreferenced)
    }

    /// Make every owned object a cache object, which outlives this process
    /// as ordinary content until eviction removes it. Returns the promoted
    /// digests, or, after trying every object, the first failure. A server stopping gracefully calls this after reclamation,
    /// so a saved definition that a remaining resource named still resubmits
    /// in the next session; a crashed server promotes nothing.
    pub fn promote_owned(&self) -> Result<Vec<ContentDigest>> {
        let Some(owned) = &self.owned else {
            return Ok(Vec::new());
        };
        let _lock = owned.lock();
        let mut promoted = Vec::new();
        let mut failed = None;
        // One object that fails to promote does not keep the others owned.
        for digest in owned.objects()? {
            match self.promote(owned, &digest) {
                Ok(()) => promoted.push(digest),
                Err(error) => failed = failed.or(Some(error)),
            }
        }
        match failed {
            Some(error) => Err(error),
            None => Ok(promoted),
        }
    }

    /// Make the owned object `digest`, if there is one, a cache object: link
    /// it into the cache, then unlink it from the owned store, so a reader
    /// always finds one of the two (`locate`). Only bytes that hash to
    /// `digest` enter the cache: an owned copy this process does not trust
    /// as it is now is hashed first, and one that does not hash to `digest`
    /// is an error that keeps it owned. One the cache already holds stays as
    /// it is, and the owned copy goes once the cache's hashes to `digest`; a
    /// corrupt cache copy is an error that keeps the owned one. Callers hold
    /// the owned lock.
    fn promote(&self, owned: &Owned, digest: &ContentDigest) -> Result<()> {
        let from = owned.path(digest);
        let to = self.path(digest);
        let failed = |error: io::Error| {
            Error::Io(io::Error::new(
                error.kind(),
                format!("promoting owned object {}: {error}", digest.hex()),
            ))
        };
        match fs::symlink_metadata(&from) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(failed(e)),
        }
        fs::create_dir_all(self.root.join("sha256")).map_err(failed)?;
        // The stamp the owned copy has, trusted, just before it is linked:
        // the only one the link may carry this process's trust from. None
        // when the cache holds the object already, or the copy changed while
        // it was hashed.
        let context = |error: Error| match error {
            Error::Io(error) => failed(error),
            error => error,
        };
        let mut carried = None;
        if !self.holds_in(&to).map_err(context)? {
            let Intact::Holds(stamp) = self.intact(digest, &from).map_err(context)? else {
                return Err(Error::Integrity(format!(
                    "promoting owned object {}: the owned copy is corrupt; keeping it owned",
                    digest.hex()
                )));
            };
            carried = stamp;
        }
        match fs::hard_link(&from, &to) {
            Ok(()) => {}
            // The cache holds it already: keep that one, if it is intact.
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&to).is_ok_and(|m| m.is_file()) =>
            {
                carried = None;
                if let Intact::Corrupt = self.intact(digest, &to).map_err(context)? {
                    return Err(Error::Integrity(format!(
                        "promoting owned object {}: the cache's copy is corrupt; \
                         keeping the owned copy",
                        digest.hex()
                    )));
                }
            }
            Err(e) => return Err(failed(e)),
        }
        #[cfg(test)]
        hook(Hook::Linked);
        remove_if_present(&from).map_err(failed)?;
        #[cfg(test)]
        hook(Hook::Promoted);
        // Still the file trusted before the link, which changes only its
        // ctime. Any other record names a stamp no file has any more. Looked
        // at under the verified lock, as `trust_if_unchanged` does.
        if let Some(stamp) = carried {
            let mut verified = self.lock();
            if let Ok(metadata) = fs::metadata(&to) {
                if Stamp::of_metadata(&metadata).same_unmodified_file(&stamp) {
                    verified.insert(digest.clone(), Stamp::of_metadata(&metadata));
                }
            }
        }
        Ok(())
    }

    /// Whether the file at `path` holds `digest`'s bytes: trusted as this
    /// process last hashed it, exactly, or hashed now. Bytes that hash to
    /// `digest` without changing while hashed become trusted, and their
    /// stamp is the answer's.
    fn intact(&self, digest: &ContentDigest, path: &Path) -> Result<Intact> {
        let mut file = fs::File::open(path)?;
        if let Some(stamp) = self.trusted(digest, &file)? {
            return Ok(Intact::Holds(Some(stamp)));
        }
        let before = Stamp::of(&file)?;
        if transfer(&mut file, &mut io::sink())? != *digest {
            return Ok(Intact::Corrupt);
        }
        if !self.trust_if_unchanged(digest, &file, before)? {
            return Ok(Intact::Holds(None));
        }
        Ok(Intact::Holds(Some(before)))
    }

    /// Trust `digest` at `before`, the stamp `file` had when its bytes were
    /// hashed, if it still has it and is still the file reads of `digest`
    /// are served from. The look and the record are one step under the
    /// verified lock, so a reader never replaces a newer record, such as the
    /// one a promotion leaves, with a stamp the file no longer has, or with
    /// another file's: one stamp per digest is trusted, and session evidence
    /// can hold the same bytes as a cache or owned object. Returns whether it
    /// trusted it.
    fn trust_if_unchanged(
        &self,
        digest: &ContentDigest,
        file: &fs::File,
        before: Stamp,
    ) -> io::Result<bool> {
        #[cfg(test)]
        hook(Hook::Hashed);
        let mut verified = self.lock();
        if Stamp::of(file)? != before || !self.serves(digest, &before)? {
            return Ok(false);
        }
        verified.insert(digest.clone(), before);
        Ok(true)
    }

    /// Whether reads of `digest` are served from the file `stamp` describes
    /// (`served`).
    fn serves(&self, digest: &ContentDigest, stamp: &Stamp) -> io::Result<bool> {
        let Some(path) = self.served(digest)? else {
            return Ok(false);
        };
        Ok(match fs::symlink_metadata(path) {
            Ok(metadata) => (metadata.dev(), metadata.ino()) == (stamp.dev, stamp.ino),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        })
    }

    /// The owned lock, if this store owns objects.
    fn owned_lock(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        self.owned.as_ref().map(|owned| owned.lock())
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

    /// Apply `look` to where `digest` may be: the cache, the owned store and
    /// the session's evidence, in that order, moving on only from `NotFound`.
    /// The cache comes first, so no other copy hides a corrupt cache object,
    /// and is looked at again after the owned store, since a promotion links
    /// an object into the cache before it unlinks the owned one.
    fn locate<T>(
        &self,
        digest: &ContentDigest,
        look: impl FnMut(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        self.locate_in(digest, true, look)
    }

    /// `locate`, looking at the session's evidence only if `evidence`.
    fn locate_in<T>(
        &self,
        digest: &ContentDigest,
        evidence: bool,
        mut look: impl FnMut(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        let cached = self.path(digest);
        let mut places = vec![cached.clone()];
        if let Some(owned) = &self.owned {
            places.extend([owned.path(digest), cached]);
        }
        if let (true, Some(root)) = (evidence, &self.evidence_root) {
            places.push(root.join("sha256").join(digest.hex()));
        }
        let mut missing = None;
        for place in places {
            match look(&place) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => missing = missing.or(Some(e)),
                result => return result,
            }
        }
        Err(missing.unwrap_or_else(|| io::ErrorKind::NotFound.into()))
    }

    /// The file reads of `digest` are served from (`served`), or where the
    /// cache would hold it: callers that open it report a missing object.
    fn object_path(&self, digest: &ContentDigest) -> PathBuf {
        self.served(digest)
            .ok()
            .flatten()
            .unwrap_or_else(|| self.path(digest))
    }

    /// The file reads of `digest` are served from (`locate`), if any.
    fn served(&self, digest: &ContentDigest) -> io::Result<Option<PathBuf>> {
        match self.locate(digest, |path| {
            fs::symlink_metadata(path).map(|_| path.to_owned())
        }) {
            Ok(path) => Ok(Some(path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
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

    /// Where an object of this durability and ownership is written.
    fn directory(&self, durable: bool, owned: bool) -> PathBuf {
        if let (true, Some(store)) = (owned, &self.owned) {
            return store.root.join("sha256");
        }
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
        let owned = owned && self.owned.is_some();
        let directory = self.directory(durable, owned);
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
        let path = self.directory(durable, owned).join(digest.hex());
        let into_cache = path == self.path(&digest);
        // Naming a cache or owned object, promoting and reclaiming one are
        // ordered by this lock.
        let lock = if owned || into_cache {
            self.owned_lock()
        } else {
            None
        };
        // Only a new object becomes owned: one the cache holds stays a cache
        // object, and an ordinary put of an owned one promotes it.
        let cached = owned && self.holds_in(&self.path(&digest))?;
        if let (true, Some(store)) = (into_cache, &self.owned) {
            self.promote(store, &digest)?;
        }
        // Trust carries across the rename only from the staged file exactly
        // as it was hashed.
        let unchanged = fs::metadata(&temp).is_ok_and(|m| Stamp::of_metadata(&m) == stamp);
        let published = !cached
            && match temp.persist_noclobber(&path) {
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
        // Read under the lock: once it is released, a promotion may move an
        // owned object out of `path`. Only the file reads are served from
        // counts: an evidence object shadowed by a cache or owned one is
        // verified through that one. Looked at under the verified lock too,
        // since an evidence publication holds no owned lock.
        //
        // A new object holds the bytes that were hashed as they were staged:
        // trust it, as long as only the rename changed it (its ctime), rather
        // than reading it back. Recorded before the lock is released, and
        // looked at under the verified lock, so no promotion's newer record
        // is replaced. Verify an existing entry; never repair corruption
        // implicitly.
        let trusted = published && {
            let mut verified = self.lock();
            let named = if unchanged && self.served(&digest)?.as_ref() == Some(&path) {
                Some(Stamp::of_metadata(&fs::metadata(&path)?))
            } else {
                None
            };
            match named {
                Some(named) if named.same_unmodified_file(&stamp) => {
                    verified.insert(digest.clone(), named);
                    true
                }
                _ => false,
            }
        };
        drop(lock);
        if trusted {
            progress(0)?;
            return Ok(digest);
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
    /// would, without reading those bytes from their source. An owned object
    /// is promoted into the cache first. If the cache then holds it (a session
    /// evidence copy does not count), it is verified and this returns true; a
    /// corrupt object is an integrity error. If the cache lacks it, this
    /// returns false and the caller puts the bytes.
    pub fn reuse_cached(&self, digest: &ContentDigest) -> Result<bool> {
        let Ok(existing) = self.open_cached(digest)? else {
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
        if let Ok(existing) = self.open_cached(&digest)? {
            // Verify the existing entry; never repair corruption implicitly.
            if self.trusted(&digest, &existing)?.is_none() {
                self.verify_observed(&digest, progress)?;
            }
            return Ok(digest);
        }
        file.seek(io::SeekFrom::Start(0))?;
        self.put_reader_observed(file, true, false, progress)
    }

    /// Open the cache object `digest`, promoting an owned one first, as an
    /// ordinary put of its bytes does. Looking it up and promoting it are one
    /// step against owned publication and reclamation.
    fn open_cached(&self, digest: &ContentDigest) -> Result<io::Result<fs::File>> {
        let _lock = self.owned_lock();
        if let Some(store) = &self.owned {
            self.promote(store, digest)?;
        }
        Ok(fs::File::open(self.path(digest)))
    }

    /// Remove the files a dead writer left in the store's object and record
    /// directories: a put or record write that never reached its rename
    /// leaves a `.tmp*` file. Only digest-named objects, records and those
    /// temporary files are written there, and nothing else is touched.
    /// Callers own the store exclusively, as a server does under its lock, so
    /// no live write can be removed. A file that cannot be removed does not
    /// keep the others; the first failure, naming its path, is returned at
    /// the end.
    pub fn remove_unfinished_writes(&self) -> Result<()> {
        let mut failed = None;
        let mut fail = |path: &Path, error: io::Error| {
            failed.get_or_insert_with(|| {
                Error::Io(io::Error::new(
                    error.kind(),
                    format!("{}: {error}", path.display()),
                ))
            });
        };
        for directory in [self.root.join("sha256"), self.root.join("records")] {
            // Not through a link: what it names is not this cache's.
            match fs::symlink_metadata(&directory) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => {
                    fail(&directory, io::Error::from_raw_os_error(libc::ENOTDIR));
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    fail(&directory, e);
                    continue;
                }
            }
            let entries = match fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    fail(&directory, e);
                    continue;
                }
            };
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        fail(&directory, e);
                        break;
                    }
                };
                // Named first, so the cache's objects are never stat'ed.
                if !entry.file_name().as_encoded_bytes().starts_with(b".tmp") {
                    continue;
                }
                let path = entry.path();
                match entry.file_type() {
                    Ok(kind) if kind.is_file() => {}
                    Ok(_) => continue,
                    Err(e) => {
                        fail(&path, e);
                        continue;
                    }
                }
                if let Err(e) = remove_if_present(&path) {
                    fail(&path, e);
                }
            }
        }
        failed.map_or(Ok(()), Err)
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
        let metadata = self
            .locate(digest, |path| fs::symlink_metadata(path))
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
        self.locate(digest, |path| fs::File::open(path))
            .context(Error::Integrity, digest.hex())
    }

    /// The length of the object with this digest, if the cache or the owned
    /// store holds one. Session evidence does not count: an object only there
    /// is not kept past the session, while a graceful stop promotes an owned
    /// object a remaining resource names. Only absence is `None`; any other
    /// failure to look is an error.
    pub fn cached_length(&self, digest: &ContentDigest) -> Result<Option<u64>> {
        match self.locate_in(digest, false, |path| fs::symlink_metadata(path)) {
            Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
            Ok(_) => Err(Error::Integrity(format!(
                "{}: object is not a regular file",
                digest.hex()
            ))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether a regular file is at `path`; only its absence is `false`.
    fn holds_in(&self, path: &Path) -> Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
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
        self.trust_if_unchanged(digest, &file, before)?;
        Ok(())
    }

    /// Streams into a caller-owned destination. Publish that destination only
    /// after this returns Ok: corruption is detected after the final byte.
    ///
    /// An object this process already hashed, unchanged since, is copied
    /// without hashing again; one that changes while it is copied is an error.
    /// Only a promotion's ctime change is not a change: a promotion links and
    /// unlinks the file, which changes nothing else, and records the stamp it
    /// leaves as trusted; a copy that ends in between waits for that record.
    /// The bytes stream without holding any lock.
    pub fn copy_to(&self, digest: &ContentDigest, output: &mut impl Write) -> Result<()> {
        let mut file = self.open(digest)?;
        if let Some(stamp) = self.trusted(digest, &file)? {
            let copied = copy(&mut file, output)?;
            let after = Stamp::of(&file)?;
            if copied == stamp.len
                && (after == stamp || self.promoted(digest, &file, &stamp, &after)?)
            {
                return Ok(());
            }
            self.forget_stale(digest, &stamp);
            return Err(Error::Integrity(format!(
                "{}: object changed while it was copied",
                digest.hex()
            )));
        }
        #[cfg(test)]
        hook(Hook::Hashing);
        let before = Stamp::of(&file)?;
        let actual = transfer(&mut file, output)?;
        if actual != *digest {
            self.forget(digest);
            return Err(Error::Integrity(format!("hash mismatch: {}", digest.hex())));
        }
        // Only an object that did not change while it was hashed counts.
        self.trust_if_unchanged(digest, &file, before)?;
        Ok(())
    }

    /// Whether a promotion explains why `file`, trusted as `stamp`, is now
    /// `after`: only its ctime changed, and the stamp a promotion recorded is
    /// the file's. A promotion links and unlinks before it records that
    /// stamp, so one may still be running: wait for it under the owned lock
    /// (then the verified map, the order `promote` takes them in) and look at
    /// the file again.
    fn promoted(
        &self,
        digest: &ContentDigest,
        file: &fs::File,
        stamp: &Stamp,
        after: &Stamp,
    ) -> io::Result<bool> {
        if !after.same_unmodified_file(stamp) {
            return Ok(false);
        }
        if self.lock().get(digest) == Some(after) {
            return Ok(true);
        }
        if self.owned.is_none() {
            return Ok(false);
        }
        #[cfg(test)]
        hook(Hook::Rechecking);
        let _owned = self.owned_lock();
        let now = Stamp::of(file)?;
        Ok(now.same_unmodified_file(stamp) && self.lock().get(digest) == Some(&now))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ContentDigest, Stamp>> {
        self.verified.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn forget(&self, digest: &ContentDigest) {
        self.lock().remove(digest);
    }

    /// Forget `digest`'s verification if it is still `stamp`, the one a
    /// reader trusted. A newer record, such as the one a promotion leaves
    /// while the reader copies, stays.
    fn forget_stale(&self, digest: &ContentDigest, stamp: &Stamp) {
        let mut verified = self.lock();
        if verified.get(digest) == Some(stamp) {
            verified.remove(digest);
        }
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
        {
            // An owned object stays where it is found until it is linked: a
            // promotion moves it into the cache under this lock.
            let _owned = self.owned_lock();
            let source = self.object_path(digest);
            #[cfg(test)]
            hook(Hook::Sourced);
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
            // As in `materialize_input`: the object stays put while its
            // stamp is read again.
            let _owned = self.owned_lock();
            let mut verified = self.lock();
            let Some(stamp) = verified.get(&digest).cloned() else {
                continue;
            };
            let metadata = fs::symlink_metadata(entry.path())?;
            if (metadata.dev(), metadata.ino()) != (stamp.dev, stamp.ino) {
                continue;
            }
            // A link shares the object's stamp: trust carries across the
            // unlink only from the exact one trusted.
            let unchanged = Stamp::of_metadata(&metadata) == stamp;
            fs::remove_file(entry.path())?;
            match fs::metadata(self.object_path(&digest)) {
                Ok(metadata)
                    if unchanged && Stamp::of_metadata(&metadata).same_unmodified_file(&stamp) =>
                {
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
                #[cfg(test)]
                hook(Hook::Copied);
                // Changed while copying: fall back to hashing the bytes. As in
                // `copy_to`, a promotion's ctime change is not a change.
                let after = Stamp::of(&source)?;
                if temp.as_file().metadata()?.len() != stamp.len
                    || (after != stamp && !self.promoted(digest, &source, &stamp, &after)?)
                {
                    self.forget_stale(digest, &stamp);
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
    /// Run at each [`Hook`] this thread reaches, so a test can pause one side
    /// of a race at a known step.
    static HOOK: std::cell::RefCell<Option<HookFn>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
type HookFn = Box<dyn FnMut(Hook)>;

/// Steps a test can pause at (`HOOK`).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hook {
    /// `promote` has linked an object into the cache and not yet unlinked
    /// the owned one.
    Linked,
    /// `promote` has linked and unlinked an object, and not yet recorded the
    /// stamp that leaves.
    Promoted,
    /// An object's bytes are hashed, and their stamp not yet recorded.
    Hashed,
    /// `copy_to` saw only a ctime change and is about to wait for promotions.
    Rechecking,
    /// `materialize_input` has chosen the file it links.
    Sourced,
    /// `temporary_copy` has copied a trusted object and not yet looked at
    /// it again.
    Copied,
    /// `copy_to` is about to hash an object it does not trust.
    Hashing,
}

#[cfg(test)]
fn hook(at: Hook) {
    HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(at)
        }
    });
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
#[cfg(test)]
mod owned_tests;
