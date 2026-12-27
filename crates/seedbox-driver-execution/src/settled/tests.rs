use super::*;

fn later() -> SystemTime {
    SystemTime::now() + SETTLED * 10
}

/// The digest and the bytes read from the file to produce it.
fn hashed(path: &Path, started: SystemTime) -> (ContentDigest, usize) {
    let mut bytes = 0;
    let digest = file_digest_at(path, u64::MAX, started, &mut |n| bytes += n).unwrap();
    (digest, bytes)
}

#[test]
fn a_settled_file_is_hashed_once_until_it_changes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("engine");
    fs::write(&path, vec![7; 200 * 1024]).unwrap();
    let (digest, bytes) = hashed(&path, later());
    assert_eq!(digest, ContentDigest::of(&[7; 200 * 1024]));
    assert_eq!(bytes, 200 * 1024);
    assert_eq!(hashed(&path, later()), (digest, 0));
    // Rewritten in place, and replaced by another file at the same path (a
    // rebuilt engine): each is hashed and gives its new bytes' digest.
    fs::write(&path, vec![8; 100 * 1024]).unwrap();
    assert_eq!(
        hashed(&path, later()),
        (ContentDigest::of(&[8; 100 * 1024]), 100 * 1024)
    );
    let replacement = root.path().join("replacement");
    fs::write(&replacement, vec![9; 100 * 1024]).unwrap();
    fs::rename(&replacement, &path).unwrap();
    let replaced = ContentDigest::of(&[9; 100 * 1024]);
    assert_eq!(hashed(&path, later()), (replaced.clone(), 100 * 1024));
    assert_eq!(hashed(&path, later()), (replaced, 0));
}

/// The file's own ctime, so the test does not depend on how long it runs.
fn ctime(path: &Path) -> SystemTime {
    let metadata = fs::metadata(path).unwrap();
    SystemTime::UNIX_EPOCH
        + Duration::new(
            metadata.ctime().try_into().unwrap(),
            metadata.ctime_nsec().try_into().unwrap(),
        )
}

#[test]
fn a_recently_changed_file_is_hashed_every_time() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("engine");
    fs::write(&path, vec![7; 64 * 1024]).unwrap();
    let changed = ctime(&path);
    let (digest, _) = hashed(&path, changed);
    assert_eq!(hashed(&path, changed), (digest.clone(), 64 * 1024));
    // Exactly SETTLED after the change is still too recent; any later is not.
    assert_eq!(
        hashed(&path, changed + SETTLED),
        (digest.clone(), 64 * 1024)
    );
    let settled = changed + SETTLED + Duration::from_nanos(1);
    assert_eq!(hashed(&path, settled), (digest.clone(), 64 * 1024));
    assert_eq!(hashed(&path, settled), (digest, 0));
}

#[test]
fn a_same_length_rewrite_with_new_times_is_hashed_again() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("engine");
    fs::write(&path, vec![7; 64 * 1024]).unwrap();
    let (_, bytes) = hashed(&path, later());
    assert_eq!(bytes, 64 * 1024);
    // Same inode and length: only the times tell the rewrite apart. Setting
    // mtime makes it differ even with one-second timestamps.
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    std::io::Write::write_all(&mut &file, &[8; 64 * 1024]).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000))
        .unwrap();
    drop(file);
    assert_eq!(
        hashed(&path, later()),
        (ContentDigest::of(&[8; 64 * 1024]), 64 * 1024)
    );
}

#[test]
fn a_file_changed_while_it_is_hashed_is_not_remembered() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("engine");
    fs::write(&path, vec![7; 200 * 1024]).unwrap();
    let mut changed = false;
    file_digest_at(&path, u64::MAX, later(), &mut |_| {
        if !changed {
            changed = true;
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000))
                .unwrap();
        }
    })
    .unwrap();
    assert!(changed);
    let (digest, bytes) = hashed(&path, later());
    assert_eq!(digest, ContentDigest::of(&[7; 200 * 1024]));
    assert_eq!(bytes, 200 * 1024);
    assert_eq!(hashed(&path, later()), (digest, 0));
}

#[test]
fn the_size_limit_holds_for_remembered_files() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("kernel");
    fs::write(&path, vec![1; 4096]).unwrap();
    file_digest_at(&path, 4096, later(), &mut |_| {}).unwrap();
    assert!(file_digest_at(&path, 4095, later(), &mut |_| {})
        .unwrap_err()
        .to_string()
        .contains("exceeds"));
}

/// The digest `store_file_at` gives and the bytes the store read for it.
fn stored(store: &ContentStore, path: &Path) -> Result<(ContentDigest, u64)> {
    let mut bytes = 0;
    let digest = store_file_at(store, path, later(), &mut |n| {
        bytes += n;
        Ok(())
    })?;
    Ok((digest, bytes))
}

#[test]
fn a_stored_file_is_reused_only_while_its_object_is_intact() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("engine");
    fs::write(&path, b"engine bytes").unwrap();
    let store =
        ContentStore::new(root.path().join("store")).with_owned_objects(root.path().join("owned"));
    let object = root.path().join("store/sha256");
    let (digest, bytes) = stored(&store, &path).unwrap();
    assert_eq!(digest, ContentDigest::of(b"engine bytes"));
    assert!(bytes > 0);
    // Remembered and present: the same digest without reading the file.
    assert_eq!(stored(&store, &path).unwrap(), (digest.clone(), 0));
    // A removed object is stored again from the file.
    fs::remove_file(object.join(digest.hex())).unwrap();
    let (again, bytes) = stored(&store, &path).unwrap();
    assert_eq!(again, digest);
    assert!(bytes > 0);
    store.verify(&digest).unwrap();
    // A corrupt object is refused, never repaired.
    fs::write(object.join(digest.hex()), b"corrupt bytes").unwrap();
    assert!(matches!(stored(&store, &path), Err(Error::Integrity(_))));
    // An owned object is promoted to a reusable input, as a put would.
    fs::remove_file(object.join(digest.hex())).unwrap();
    assert_eq!(
        store.put_reader_owned(&b"engine bytes"[..]).unwrap(),
        digest
    );
    assert!(store.owns(&digest).unwrap());
    assert_eq!(stored(&store, &path).unwrap(), (digest.clone(), 0));
    assert!(!store.owns(&digest).unwrap());
    assert!(object.join(digest.hex()).is_file());
    assert!(store.reclaim_owned(&Default::default()).unwrap().is_empty());
    store.verify(&digest).unwrap();
}

#[test]
fn a_session_evidence_copy_does_not_count_as_stored() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("command-line");
    fs::write(&path, b"same bytes as a log").unwrap();
    let cache = root.path().join("cache");
    let session = root.path().join("session");
    let store = ContentStore::with_ephemeral_evidence(&cache, &session);
    // Remembered, and present only as session evidence.
    let (digest, _) = hashed(&path, later());
    assert_eq!(store.put_unsynced(b"same bytes as a log").unwrap(), digest);
    assert!(!cache.join("sha256").join(digest.hex()).exists());
    let (stored_digest, bytes) = stored(&store, &path).unwrap();
    assert_eq!(stored_digest, digest);
    assert!(bytes > 0);
    fs::remove_dir_all(&session).unwrap();
    ContentStore::new(&cache).verify(&digest).unwrap();
}

#[test]
fn engine_digest_and_bounded_digest_accept_files_larger_than_guest_asset_limit() {
    use sha2::{Digest, Sha256};
    use std::io::{Seek, SeekFrom, Write};

    let mut large = tempfile::NamedTempFile::new().unwrap();
    large
        .as_file_mut()
        .set_len(admission::RUNTIME_INPUT_LIMIT)
        .unwrap();
    large.seek(SeekFrom::End(0)).unwrap();
    large.write_all(b"x").unwrap();

    let mut expected = Sha256::new();
    let zeros = [0; 65536];
    for _ in 0..admission::RUNTIME_INPUT_LIMIT / zeros.len() as u64 {
        expected.update(zeros);
    }
    expected.update(b"x");
    let expected = ContentDigest::finish(expected);

    assert_eq!(engine_digest(large.path()).unwrap(), expected);
    assert_eq!(
        file_digest_bounded(large.path(), crate::runtime_assets::COMPRESSED_LIMIT).unwrap(),
        expected
    );
    assert!(file_digest(large.path())
        .unwrap_err()
        .to_string()
        .contains("exceeds 256 MiB"));
}
