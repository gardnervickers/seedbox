//! Digests of the runtime files every preparation reads again: the engine,
//! the runtime package and its guest files. A file can change under the same
//! path, so its bytes are hashed again whenever its identity has changed
//! since this process last hashed it, and only a settled file is remembered.
//!
//! Settled means its ctime was at least [`SETTLED`] older than the moment
//! hashing began, and the file kept the same identity (device, inode, length,
//! mtime, ctime) throughout, both through the descriptor that was hashed and
//! at the path. Every change to a file's bytes, and every new file given a
//! reused inode number, gets the current time as its ctime, which ordinary
//! writes, renames and timestamp calls cannot set back. So a remembered
//! identity cannot survive a change made after hashing began, even with
//! one-second timestamps. What this does not cover is the system clock
//! stepping back by more than [`SETTLED`], or a caller deliberately setting
//! ctime (macOS `setattrlist` lists it as settable). A file changed less than
//! [`SETTLED`] before preparation is hashed again next time. The cache lives
//! in this process only.
use crate::{
    admission,
    store::{ContentDigest, ContentStore},
    Context, Error, Result,
};
use std::{
    collections::HashMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime},
};

/// How long before hashing a file's last change must be for its identity to
/// be remembered: more than the coarsest timestamp of a supported filesystem
/// (one second).
const SETTLED: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Identity {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            len: metadata.len(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
    /// Whether the last change is at least [`SETTLED`] before `started`.
    fn settled(&self, started: SystemTime) -> bool {
        let Some(limit) = started
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|now| now.checked_sub(SETTLED))
        else {
            return false;
        };
        match (u64::try_from(self.ctime.0), u32::try_from(self.ctime.1)) {
            (Ok(seconds), Ok(nanos)) => Duration::new(seconds, nanos) < limit,
            _ => false,
        }
    }
}

static REMEMBERED: LazyLock<Mutex<HashMap<PathBuf, (Identity, ContentDigest)>>> =
    LazyLock::new(Mutex::default);

fn remembered() -> std::sync::MutexGuard<'static, HashMap<PathBuf, (Identity, ContentDigest)>> {
    REMEMBERED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The remembered digest of the file at `path`, if its identity is the one
/// remembered.
fn lookup(path: &Path, identity: Identity) -> Option<ContentDigest> {
    remembered()
        .get(path)
        .filter(|(known, _)| *known == identity)
        .map(|(_, digest)| digest.clone())
}

/// Remember `digest` for `path` when the file was settled when hashing began
/// at `started` and kept `before` throughout, both through the descriptor that
/// was hashed (`after`) and at the path (`now`). Otherwise forget the path.
fn record(
    path: &Path,
    started: SystemTime,
    before: Identity,
    after: Identity,
    digest: &ContentDigest,
) {
    let now = fs::metadata(path).ok().map(|m| Identity::of(&m));
    let mut remembered = remembered();
    if before.settled(started) && after == before && now == Some(before) {
        remembered.insert(path.to_owned(), (before, digest.clone()));
    } else {
        remembered.remove(path);
    }
}

/// SHA-256 of the runtime input at `path`, at most
/// [`admission::RUNTIME_INPUT_LIMIT`] bytes long, hashed again only when its
/// identity has changed (see the module documentation).
pub fn file_digest(path: &Path) -> Result<ContentDigest> {
    file_digest_bounded(path, admission::RUNTIME_INPUT_LIMIT)
}

/// SHA-256 of the retained engine executable at `path`, without the
/// [`admission::RUNTIME_INPUT_LIMIT`] guest-asset cap (mirroring
/// [`admission::engine_digest`]), hashed again only when its identity has
/// changed.
pub fn engine_digest(path: &Path) -> Result<ContentDigest> {
    file_digest_at(path, u64::MAX, SystemTime::now(), &mut |_| {})
}

/// SHA-256 of the file at `path`, at most `limit` bytes long, hashed again
/// only when its identity has changed.
pub(crate) fn file_digest_bounded(path: &Path, limit: u64) -> Result<ContentDigest> {
    file_digest_at(path, limit, SystemTime::now(), &mut |_| {})
}

fn file_digest_at(
    path: &Path,
    limit: u64,
    started: SystemTime,
    read: &mut dyn FnMut(usize),
) -> Result<ContentDigest> {
    let (mut file, metadata) = admission::open_input(path, Some(limit))?;
    let before = Identity::of(&metadata);
    if let Some(digest) = lookup(path, before) {
        return Ok(digest);
    }
    let digest = admission::hash_input(path, &mut file, Some(limit), read)?;
    let after = Identity::of(
        &file
            .metadata()
            .context(Error::Setup, format!("runtime input {}", path.display()))?,
    );
    record(path, started, before, after, &digest);
    Ok(digest)
}

/// Store the file at `path` as `ContentStore::put_file` does, without
/// hashing it again while its identity is unchanged and the store's cache
/// still holds its object intact. Reusing the object promotes it as an
/// ordinary put would, so an object some resource owned becomes a reusable
/// input.
pub fn store_file(store: &ContentStore, path: &Path) -> Result<ContentDigest> {
    store_file_at(store, path, SystemTime::now(), &mut |_| Ok(()))
}

fn store_file_at(
    store: &ContentStore,
    path: &Path,
    started: SystemTime,
    progress: &mut impl FnMut(u64) -> io::Result<()>,
) -> Result<ContentDigest> {
    let mut file = fs::File::open(path)?;
    let before = Identity::of(&file.metadata()?);
    if let Some(digest) = lookup(path, before) {
        if store.reuse_cached(&digest)? {
            return Ok(digest);
        }
    }
    // Hashed through this descriptor, so `after` is the identity of the file
    // whose bytes the digest names.
    let digest = store.put_open_file_observed(&mut file, progress)?;
    let after = Identity::of(&file.metadata()?);
    record(path, started, before, after, &digest);
    Ok(digest)
}

#[cfg(test)]
mod tests;
