//! Digests of the runtime files every preparation reads again: the engine,
//! the runtime package and its guest files. A file can change under the same
//! path, so its bytes are hashed again whenever its identity has changed
//! since this process last hashed it, and only a settled file is remembered.
//!
//! Settled means its ctime was at least [`SETTLED`] older than the moment
//! hashing began, and the opened file kept the same identity (device, inode,
//! length, mtime, ctime) throughout. Every change to a file's bytes, and every
//! new file given a reused inode number, gets the current time as its ctime,
//! which no call can set back. So a remembered identity cannot survive a
//! change made after hashing began, even with one-second timestamps. What
//! this does not cover is the system clock stepping back by more than
//! [`SETTLED`]. A file changed less than that before preparation is hashed
//! again next time. The cache lives in this process only.
use crate::{
    store::{ContentDigest, ContentStore},
    Context, Error, Result,
};
use std::{
    collections::HashMap,
    fs,
    io::Read,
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

/// The remembered digest of the file `file` opened at `path`, if its identity
/// is the one remembered.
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
) -> Result<()> {
    let now = fs::metadata(path).ok().map(|m| Identity::of(&m));
    let mut remembered = remembered();
    if before.settled(started) && after == before && now == Some(before) {
        remembered.insert(path.to_owned(), (before, digest.clone()));
    } else {
        remembered.remove(path);
    }
    Ok(())
}

/// SHA-256 of the file at `path`, at most `limit` bytes long, hashed again
/// only when its identity has changed (see the module documentation).
pub fn file_digest(path: &Path, limit: u64) -> Result<ContentDigest> {
    file_digest_at(path, limit, SystemTime::now(), &mut |_| {})
}

fn file_digest_at(
    path: &Path,
    limit: u64,
    started: SystemTime,
    read: &mut dyn FnMut(usize),
) -> Result<ContentDigest> {
    use sha2::{Digest, Sha256};
    let input = || format!("runtime input {}", path.display());
    let mut file = fs::File::open(path).context(Error::Setup, input())?;
    let before = Identity::of(&file.metadata().context(Error::Setup, input())?);
    let too_large = || {
        Error::Setup(format!(
            "{}: exceeds {}",
            input(),
            crate::limits::Size(limit)
        ))
    };
    if before.len > limit {
        return Err(too_large());
    }
    if let Some(digest) = lookup(path, before) {
        return Ok(digest);
    }
    let mut hash = Sha256::new();
    let mut data = [0; 65536];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut data).context(Error::Setup, input())?;
        if n == 0 {
            break;
        }
        read(n);
        total += n as u64;
        if total > limit {
            return Err(too_large());
        }
        hash.update(&data[..n]);
    }
    let digest = ContentDigest::finish(hash);
    let after = Identity::of(&file.metadata().context(Error::Setup, input())?);
    record(path, started, before, after, &digest)?;
    Ok(digest)
}

/// Store the file at `path` as `ContentStore::put_file` does, without
/// hashing it again while its identity is unchanged and the store still
/// holds its object intact. An object some resource owns is put again, so
/// that an ordinary put still makes it a reusable input.
pub fn store_file(store: &ContentStore, path: &Path) -> Result<ContentDigest> {
    store_file_at(store, path, SystemTime::now())
}

fn store_file_at(store: &ContentStore, path: &Path, started: SystemTime) -> Result<ContentDigest> {
    let file = fs::File::open(path)?;
    let before = Identity::of(&file.metadata()?);
    if let Some(digest) = lookup(path, before) {
        if store.owns(&digest).is_ok_and(|owned| !owned) && store.verify(&digest).is_ok() {
            return Ok(digest);
        }
    }
    let digest = store.put_file(path)?;
    let after = Identity::of(&file.metadata()?);
    record(path, started, before, after, &digest)?;
    Ok(digest)
}

#[cfg(test)]
mod tests;
