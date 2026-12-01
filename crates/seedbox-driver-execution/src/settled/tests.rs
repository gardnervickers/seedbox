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

#[test]
fn a_recently_changed_file_is_hashed_every_time() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("engine");
    fs::write(&path, vec![7; 64 * 1024]).unwrap();
    let now = SystemTime::now();
    let (digest, _) = hashed(&path, now);
    assert_eq!(hashed(&path, now), (digest, 64 * 1024));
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

#[test]
fn a_stored_file_is_reused_only_while_its_object_is_intact_and_not_owned() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("engine");
    fs::write(&path, b"engine bytes").unwrap();
    let store =
        ContentStore::new(root.path().join("store")).with_owned_objects(root.path().join("owned"));
    let object = root.path().join("store/sha256");
    let digest = store_file_at(&store, &path, later()).unwrap();
    assert_eq!(digest, ContentDigest::of(b"engine bytes"));
    // Remembered and present: the same digest without a put.
    assert_eq!(store_file_at(&store, &path, later()).unwrap(), digest);
    // A removed object is stored again from the file.
    fs::remove_file(object.join(digest.hex())).unwrap();
    assert_eq!(store_file_at(&store, &path, later()).unwrap(), digest);
    store.verify(&digest).unwrap();
    // A corrupt object is refused, never repaired.
    fs::write(object.join(digest.hex()), b"corrupt bytes").unwrap();
    assert!(matches!(
        store_file_at(&store, &path, later()),
        Err(Error::Integrity(_))
    ));
    // An owned object becomes a reusable input through an ordinary put.
    fs::remove_file(object.join(digest.hex())).unwrap();
    assert_eq!(
        store.put_reader_owned(&b"engine bytes"[..]).unwrap(),
        digest
    );
    assert!(store.owns(&digest).unwrap());
    assert_eq!(store_file_at(&store, &path, later()).unwrap(), digest);
    assert!(!store.owns(&digest).unwrap());
    assert!(object.join(digest.hex()).is_file());
}
