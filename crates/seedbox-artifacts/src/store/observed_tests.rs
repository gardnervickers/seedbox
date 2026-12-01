use super::*;

#[test]
fn cancellation_covers_hash_and_copy_and_cleans_unpublished_files() {
    const SIZE: u64 = 256 * 1024;
    // A new file is hashed, then copied while hashed; nothing reads it back.
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    fs::write(&source, vec![31; SIZE as usize]).unwrap();
    let mut bytes = 0;
    ContentStore::new(root.path().join("store"))
        .put_file_observed(&source, &mut |count| {
            bytes += count;
            Ok(())
        })
        .unwrap();
    assert_eq!(bytes, 2 * SIZE);
    for (stop, published) in [(64 * 1024, false), (SIZE + 64 * 1024, false)] {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::write(&source, vec![31; SIZE as usize]).unwrap();
        let store = ContentStore::new(root.path().join("store"));
        let mut bytes = 0;
        let result = store.put_file_observed(&source, &mut |count| {
            assert!(count <= 64 * 1024);
            bytes += count;
            if bytes >= stop {
                Err(io::Error::other("cancelled by observer"))
            } else {
                Ok(())
            }
        });
        assert!(matches!(result, Err(Error::Io(e)) if e.to_string() == "cancelled by observer"));
        assert_eq!(bytes, stop);
        let directory = store.root.join("sha256");
        let entries: Vec<_> = if directory.exists() {
            fs::read_dir(directory)
                .unwrap()
                .map(|entry| entry.unwrap())
                .collect()
        } else {
            vec![]
        };
        assert_eq!(entries.len(), usize::from(published));
        for entry in entries {
            let digest = ContentDigest::try_from(entry.file_name().into_string().unwrap()).unwrap();
            store.verify(&digest).unwrap();
        }
    }
}

#[test]
fn cache_hits_still_observe_cancellation_and_existing_corruption_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    fs::write(&source, b"original").unwrap();
    let store = ContentStore::new(root.path().join("store"));
    let digest = store.put_file(&source).unwrap();
    assert!(store
        .put_file_observed(&source, &mut |_| Err(io::Error::other("cancelled")))
        .is_err());
    // A changed length invalidates the stamp even on coarse-timestamp filesystems.
    fs::write(store.path(&digest), b"corrupt").unwrap();
    let mut processed = 0;
    assert!(matches!(
        store.put_file_observed(&source, &mut |n| {
            processed += n;
            Ok(())
        }),
        Err(Error::Integrity(_))
    ));
    assert!(processed > 0, "existing object must be reverified");
}

#[test]
fn trusted_copies_are_not_hashed_again_and_a_changed_object_is() {
    let hashed = || HASHED.with(|hashed| hashed.get());
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::new(root.path());
    let bytes = vec![7; 256 * 1024];
    let digest = store.put(&bytes).unwrap();
    let before = hashed();
    let mut copy = Vec::new();
    store.copy_to(&digest, &mut copy).unwrap();
    assert_eq!(hashed(), before, "this process hashed the object at put");
    assert_eq!(copy, bytes);
    // A store in another process has hashed nothing, so it hashes as it copies.
    let other = ContentStore::new(root.path());
    other.copy_to(&digest, &mut Vec::new()).unwrap();
    assert_eq!(hashed(), before + bytes.len() as u64);
    // A changed object is no longer trusted, so its copy is hashed and fails.
    let mut corrupt = bytes.clone();
    corrupt[0] ^= 1;
    fs::write(store.path(&digest), &corrupt).unwrap();
    assert!(matches!(
        store.copy_to(&digest, &mut Vec::new()),
        Err(Error::Integrity(_))
    ));
}

#[test]
fn a_fresh_put_reads_its_bytes_once_and_an_existing_corrupt_object_still_fails() {
    let hashed = || HASHED.with(|hashed| hashed.get());
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::new(root.path());
    let bytes = vec![9; 256 * 1024];
    let before = hashed();
    let digest = store.put(&bytes).unwrap();
    assert_eq!(hashed(), before + bytes.len() as u64, "no read-back");
    // Trusted from the write: neither a verify nor a copy reads it again.
    store.verify(&digest).unwrap();
    store.copy_to(&digest, &mut Vec::new()).unwrap();
    assert_eq!(hashed(), before + bytes.len() as u64);
    // A changed object is no longer trusted: putting its bytes again reads
    // it, and refuses it rather than repairing it.
    let mut corrupt = bytes.clone();
    corrupt[0] ^= 1;
    fs::write(store.path(&digest), &corrupt).unwrap();
    assert!(matches!(store.put(&bytes), Err(Error::Integrity(_))));
    assert_eq!(fs::read(store.path(&digest)).unwrap(), corrupt);
}

#[test]
fn a_named_file_is_read_once_and_refused_before_it_is_named() {
    let hashed = || HASHED.with(|hashed| hashed.get());
    let root = tempfile::tempdir().unwrap();
    let owned = root.path().join("owned");
    let store = ContentStore::new(root.path().join("store")).with_owned_objects(&owned);
    let bytes = vec![3; 256 * 1024];
    let digest = ContentDigest::of(&bytes);
    let source = root.path().join("body.bin");
    fs::write(&source, &bytes).unwrap();
    let length = Some(bytes.len() as u64);
    let other = ContentDigest::of(b"other bytes");
    assert!(matches!(
        store.put_file_owned_named(&source, &other, length, &mut |_| Ok(())),
        Err(Error::Integrity(_))
    ));
    assert!(matches!(
        store.put_file_owned_named(&source, &digest, Some(1), &mut |_| Ok(())),
        Err(Error::Integrity(_))
    ));
    // Neither refusal left an object or a staged file.
    for directory in [store.root.join("sha256"), owned.join("sha256")] {
        assert_eq!(
            fs::read_dir(&directory).map_or(0, |entries| entries.count()),
            0
        );
    }
    let before = hashed();
    store
        .put_file_owned_named(&source, &digest, length, &mut |_| Ok(()))
        .unwrap();
    assert_eq!(hashed(), before + bytes.len() as u64, "one pass");
    assert_eq!(
        fs::read(owned.join("sha256").join(digest.hex())).unwrap(),
        bytes
    );
    assert!(!store.path(&digest).exists());
    assert_eq!(store.owned_objects().unwrap(), BTreeSet::from([digest]));
    assert!(source.exists(), "the caller removes its file");
}
