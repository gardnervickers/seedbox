use super::*;
use crate::test_support::rewrite_in_place;

fn hashed() -> u64 {
    HASHED.with(|hashed| hashed.get())
}

#[test]
fn cancellation_covers_hash_and_copy_and_cleans_unpublished_files() {
    const SIZE: u64 = 256 * 1024;
    // A new file is hashed, then copied while hashed; nothing reads it back.
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    fs::write(&source, vec![31; SIZE as usize]).unwrap();
    let mut bytes = 0;
    let mut calls = 0;
    let digest = ContentStore::new(root.path().join("store"))
        .put_file_observed(&source, &mut |count| {
            bytes += count;
            calls += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(bytes, 2 * SIZE);
    // The observer is consulted once more after the object is named, so a
    // cancellation requested while it was named is still reported (and the
    // completed object may remain).
    let store = ContentStore::new(root.path().join("cancelled"));
    let mut call = 0;
    let result = store.put_file_observed(&source, &mut |_| {
        call += 1;
        if call == calls {
            Err(io::Error::other("cancelled by observer"))
        } else {
            Ok(())
        }
    });
    assert!(matches!(result, Err(Error::Io(e)) if e.to_string() == "cancelled by observer"));
    assert!(
        store.path(&digest).exists(),
        "the last check follows naming"
    );
    for stop in [64 * 1024, SIZE + 64 * 1024] {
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
        let entries = fs::read_dir(directory)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(entries, 0, "a cancelled put left an object or staged file");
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
    rewrite_in_place(&store.path(&digest), &corrupt);
    let before = hashed();
    assert!(matches!(
        store.copy_to(&digest, &mut Vec::new()),
        Err(Error::Integrity(e)) if e.starts_with("hash mismatch")
    ));
    assert_eq!(hashed(), before + bytes.len() as u64);
}

/// A destination that appends to the object it is being copied from.
struct Grow<'a> {
    object: &'a Path,
    grown: bool,
}

impl Write for Grow<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !std::mem::replace(&mut self.grown, true) {
            fs::OpenOptions::new()
                .append(true)
                .open(self.object)?
                .write_all(b"grown")?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_trusted_object_that_changes_while_it_is_copied_fails_and_loses_its_trust() {
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::new(root.path());
    let bytes = vec![5; 256 * 1024];
    let digest = store.put(&bytes).unwrap();
    let object = store.path(&digest);
    let before = hashed();
    let mut grow = Grow {
        object: &object,
        grown: false,
    };
    assert!(matches!(
        store.copy_to(&digest, &mut grow),
        Err(Error::Integrity(e)) if e.ends_with("object changed while it was copied")
    ));
    assert_eq!(hashed(), before, "the trusted copy hashed nothing");
    // Trust is withdrawn: a verify hashes the grown object and rejects it.
    assert!(matches!(store.verify(&digest), Err(Error::Integrity(_))));
    assert!(hashed() > before);
}

#[test]
fn a_staged_file_changed_before_it_is_published_is_verified_and_rejected() {
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::new(root.path());
    let bytes = vec![3; 64 * 1024];
    let staged = store.stage(&mut bytes.as_slice(), true, false).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&*staged.path)
        .unwrap()
        .write_all(b"appended")
        .unwrap();
    let before = hashed();
    assert!(matches!(store.publish(staged), Err(Error::Integrity(_))));
    assert!(hashed() > before, "the changed file was read back");
}

#[test]
fn an_evidence_object_shadowed_by_a_cache_object_is_verified_through_it() {
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::with_ephemeral_evidence(
        root.path().join("cache"),
        root.path().join("evidence"),
    );
    let bytes = vec![4; 64 * 1024];
    let digest = store.put(&bytes).unwrap();
    // The cache object keeps its trust; the evidence copy beside it is not
    // the file reads are served from.
    store.put_unsynced(&bytes).unwrap();
    let before = hashed();
    store.copy_to(&digest, &mut Vec::new()).unwrap();
    assert_eq!(hashed(), before, "the cache object is still trusted");
    // A corrupt cache object is found by the put, not at the next read.
    let evidence = root.path().join("evidence/sha256").join(digest.hex());
    fs::remove_file(&evidence).unwrap();
    fs::write(store.path(&digest), b"corrupt").unwrap();
    assert!(matches!(
        store.put_unsynced(&bytes),
        Err(Error::Integrity(_))
    ));
}

#[test]
fn a_fresh_put_reads_its_bytes_once_and_an_existing_corrupt_object_still_fails() {
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::new(root.path());
    let bytes = vec![9; 256 * 1024];
    let before = hashed();
    let digest = store.put(&bytes).unwrap();
    assert_eq!(hashed(), before + bytes.len() as u64, "no read-back");
    // Trusted from the write: neither a verify nor a copy hashes it again.
    store.verify(&digest).unwrap();
    store.copy_to(&digest, &mut Vec::new()).unwrap();
    assert_eq!(hashed(), before + bytes.len() as u64);
    // A changed object is no longer trusted: putting its bytes again hashes
    // it, and refuses it rather than repairing it.
    let mut corrupt = bytes.clone();
    corrupt[0] ^= 1;
    rewrite_in_place(&store.path(&digest), &corrupt);
    let before = hashed();
    assert!(matches!(store.put(&bytes), Err(Error::Integrity(_))));
    // The staged bytes, then the existing object.
    assert_eq!(hashed(), before + 2 * bytes.len() as u64);
    assert_eq!(fs::read(store.path(&digest)).unwrap(), corrupt);
}

#[test]
fn a_named_file_is_read_once_and_refused_before_it_is_named() {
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
        Err(Error::Integrity(e)) if e.contains("differs from its recorded digest")
    ));
    assert!(matches!(
        store.put_file_owned_named(&source, &digest, Some(1), &mut |_| Ok(())),
        Err(Error::Integrity(e)) if e.contains("differs from its recorded length")
    ));
    // A file rewritten while it is copied is refused on the bytes copied.
    let mut seen = 0;
    let mut rewritten = false;
    let result = store.put_file_owned_named(&source, &digest, length, &mut |count| {
        seen += count;
        if seen > 0 && !rewritten {
            rewritten = true;
            fs::write(&source, vec![4; bytes.len()])?;
        }
        Ok(())
    });
    assert!(rewritten);
    assert!(matches!(
        result,
        Err(Error::Integrity(e)) if e.contains("differs from its recorded digest")
    ));
    // No refusal left an object or a staged file.
    for directory in [store.root.join("sha256"), owned.join("sha256")] {
        assert_eq!(
            fs::read_dir(&directory).map_or(0, |entries| entries.count()),
            0
        );
    }
    assert!(store.owned_objects().unwrap().is_empty());
    fs::write(&source, &bytes).unwrap();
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

#[test]
fn cached_length_counts_only_regular_cache_and_owned_objects() {
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::with_ephemeral_evidence(
        root.path().join("cache"),
        root.path().join("evidence"),
    )
    .with_owned_objects(root.path().join("owned"));
    let cached = store.put(b"cache object").unwrap();
    assert_eq!(store.cached_length(&cached).unwrap(), Some(12));
    // A graceful stop promotes an owned object a remaining resource names.
    let owned = store.put_reader_owned(&b"owned object"[..]).unwrap();
    assert!(store.owns(&owned).unwrap());
    assert_eq!(store.cached_length(&owned).unwrap(), Some(12));
    // Session evidence is not kept past the session, so it does not count.
    let evidence = store.put_unsynced(b"evidence object").unwrap();
    store.verify(&evidence).unwrap();
    assert_eq!(store.cached_length(&evidence).unwrap(), None);
    assert_eq!(
        store.cached_length(&ContentDigest::of(b"absent")).unwrap(),
        None
    );
    let directory = ContentDigest::of(b"a directory");
    fs::create_dir(store.path(&directory)).unwrap();
    assert!(matches!(
        store.cached_length(&directory),
        Err(Error::Integrity(_))
    ));
}
