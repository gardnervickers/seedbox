//! Content-store recovery, integrity and bounded streaming.
use seedbox_artifacts::store::{ContentDigest, ContentStore};
use seedbox_test_time::HangGuard;
use std::{fs, os::unix::fs::MetadataExt, time::Duration};

#[test]
fn unsynced_put_replaces_an_object_a_host_crash_truncated() {
    // Unsynced objects can survive a host crash renamed into place but empty
    // or short. The same bytes put again must not fail on that object forever.
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path());
    let bytes = b"{\"identity\":1}";
    let digest = store.put_unsynced(bytes).unwrap();
    let object = directory.path().join("sha256").join(digest.hex());
    std::fs::write(&object, b"").unwrap();
    assert!(store.verify(&digest).is_err());
    assert_eq!(store.put_unsynced(bytes).unwrap(), digest);
    store.verify(&digest).unwrap();
    std::fs::write(&object, b"").unwrap();
    let file = directory.path().join("log");
    std::fs::write(&file, bytes).unwrap();
    assert_eq!(store.put_file_unsynced(&file).unwrap(), digest);
    store.verify(&digest).unwrap();
}

#[test]
fn content_store_never_silently_repairs_corruption_or_accepts_path_digests() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path());
    let hash = store.put(b"input").unwrap();
    let copied = tempfile::tempdir().unwrap();
    let private = store.materialize(&hash, copied.path()).unwrap();
    fs::write(&private, b"backend changed its private input").unwrap();
    assert_eq!(store.read(&hash).unwrap(), b"input");
    fs::write(directory.path().join("sha256").join(hash.hex()), b"corrupt").unwrap();
    assert!(store.put(b"input").is_err());
    assert!(serde_json::from_str::<ContentDigest>("\"../../outside\"").is_err());
}

#[test]
fn materialize_never_replaces_a_copy_or_leaves_a_temporary_file() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path().join("store"));
    let digest = store.put(b"input").unwrap();
    let inputs = directory.path().join("inputs");
    let path = store.materialize(&digest, &inputs).unwrap();
    fs::write(&path, b"backend changed its private input").unwrap();
    assert!(store.materialize(&digest, &inputs).is_err());
    assert_eq!(
        fs::read(&path).unwrap(),
        b"backend changed its private input"
    );
    assert_eq!(fs::read_dir(&inputs).unwrap().count(), 1);
}

#[test]
fn large_artifacts_stream_with_bounded_reads_and_corrupt_copies_are_not_published() {
    use std::io::{self, Read};
    struct BoundedSource(usize);
    impl Read for BoundedSource {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            assert!(buffer.len() <= 64 * 1024);
            let count = buffer.len().min(self.0);
            buffer[..count].fill(7);
            self.0 -= count;
            Ok(count)
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path().join("store"));
    let size = 12 * 1024 * 1024;
    let digest = store.put_reader(BoundedSource(size)).unwrap();
    assert!(store
        .read(&digest)
        .unwrap_err()
        .to_string()
        .contains("read limit"));
    let output = directory.path().join("inputs");
    let path = store.materialize(&digest, &output).unwrap();
    assert_eq!(fs::metadata(path).unwrap().len(), size as u64);
    fs::write(
        directory.path().join("store/sha256").join(digest.hex()),
        b"corrupt",
    )
    .unwrap();
    let bad_output = directory.path().join("bad-inputs");
    assert!(store.materialize(&digest, &bad_output).is_err());
    assert_eq!(fs::read_dir(bad_output).unwrap().count(), 0);
}

#[test]
fn split_store_keeps_inputs_and_derivation_cache_but_discards_session_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let session = directory.path().join("session");
    let store = ContentStore::with_ephemeral_evidence(&cache, &session);
    let binary = store.put(b"immutable binary").unwrap();
    let identity = store.put_unsynced(b"run identity").unwrap();
    let file = directory.path().join("application.log");
    fs::write(&file, b"application output").unwrap();
    let log = store.put_file_unsynced(&file).unwrap();
    let record = ContentDigest::of(b"derivation cache key");
    store.set_record(&record, &binary).unwrap();
    assert_eq!(store.read(&identity).unwrap(), b"run identity");
    assert_eq!(store.size(&log).unwrap(), 18);
    assert!(!cache.join("sha256").join(identity.hex()).exists());
    assert!(!cache.join("sha256").join(log.hex()).exists());
    // Retaining an input whose bytes appeared as evidence must still populate
    // the persistent cache, rather than reuse only the ephemeral copy.
    let promoted = store.put_unsynced(b"later becomes an input").unwrap();
    fs::write(&file, b"later becomes an input").unwrap();
    assert_eq!(store.put_file(&file).unwrap(), promoted);
    fs::remove_dir_all(&session).unwrap();
    let restarted = ContentStore::with_ephemeral_evidence(&cache, &session);
    assert_eq!(restarted.read(&binary).unwrap(), b"immutable binary");
    assert_eq!(
        restarted.read(&promoted).unwrap(),
        b"later becomes an input"
    );
    assert_eq!(restarted.record(&record), Some(binary));
    assert!(restarted.read(&identity).is_err());
    assert!(restarted.read(&log).is_err());
}

#[test]
fn session_copy_cannot_hide_a_corrupt_persistent_binary() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let session = directory.path().join("session");
    let store = ContentStore::with_ephemeral_evidence(&cache, &session);
    let bytes = b"same binary in both stores";
    let digest = store.put(bytes).unwrap();
    assert_eq!(store.put_unsynced(bytes).unwrap(), digest);
    fs::write(cache.join("sha256").join(digest.hex()), b"corrupt").unwrap();
    let source = directory.path().join("source");
    fs::write(&source, bytes).unwrap();
    assert!(store.read(&digest).is_err());
    assert!(store.put_file(&source).is_err());
    assert!(store.put(bytes).is_err());
}

#[test]
fn cached_verification_rejects_same_length_edits_and_replaced_objects() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path());
    let digest = store.put(b"original").unwrap();
    let object = directory.path().join("sha256").join(digest.hex());
    let original = fs::metadata(&object).unwrap();
    let original_modified = original.modified().unwrap();
    let original_changed = (original.ctime(), original.ctime_nsec());
    store.clone().verify(&digest).unwrap();

    // Exercise ctime invalidation with mtime and length unchanged. Some
    // filesystems update ctime on coarse ticks, so observe the change before
    // checking the shared cache populated by put().
    fs::write(&object, b"modified").unwrap();
    let file = fs::File::options().write(true).open(&object).unwrap();
    HangGuard::new(
        "content-store corruption changes ctime",
        Duration::from_secs(30),
    )
    .wait_for(|| {
        file.set_times(fs::FileTimes::new().set_modified(original_modified))
            .unwrap();
        let changed = file.metadata().unwrap();
        ((changed.ctime(), changed.ctime_nsec()) != original_changed).then_some(())
    })
    .unwrap();
    assert!(store.verify(&digest).is_err());

    fs::write(&object, b"original").unwrap();
    store.verify(&digest).unwrap();
    let replacement = directory.path().join("replacement");
    fs::write(&replacement, b"replaced").unwrap();
    fs::rename(replacement, &object).unwrap();
    assert!(store.clone().verify(&digest).is_err());
    fs::remove_file(object).unwrap();
    assert!(store.verify(&digest).is_err());
}

#[test]
fn prefix_reads_verify_the_whole_object() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path());
    let digest = store.put(b"070701 and the rest of an archive").unwrap();
    assert_eq!(store.read_prefix(&digest, 6).unwrap(), b"070701");
    let short = store.put(b"07").unwrap();
    assert_eq!(store.read_prefix(&short, 6).unwrap(), b"07");
    // Damage past the prefix still fails the read.
    let object = directory.path().join("sha256").join(digest.hex());
    fs::write(&object, b"070701 and a corrupt tail").unwrap();
    let error = store.read_prefix(&digest, 6).unwrap_err().to_string();
    assert!(error.contains("hash mismatch"), "{error}");
    fs::remove_file(object).unwrap();
    assert!(store.read_prefix(&digest, 6).is_err());
}

#[test]
fn put_file_hashes_same_length_source_rewrites() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    let store = ContentStore::new(directory.path().join("store"));
    fs::write(&source, b"original").unwrap();
    let first = store.put_file(&source).unwrap();

    fs::write(&source, b"modified").unwrap();
    let second = store.put_file(&source).unwrap();
    assert_eq!(second, ContentDigest::of(b"modified"));
    assert_ne!(first, second);
    assert_eq!(store.read(&first).unwrap(), b"original");
    assert_eq!(store.read(&second).unwrap(), b"modified");
}

fn put_file_owned(store: &ContentStore, path: &std::path::Path) -> ContentDigest {
    let digest = ContentDigest::of(&fs::read(path).unwrap());
    store
        .put_file_owned_named(path, &digest, None, &mut |_| Ok(()))
        .unwrap();
    digest
}

#[test]
fn owned_objects_are_reclaimable_until_reused_as_cache_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let store = ContentStore::new(&cache).with_owned_objects();
    let input = store.put(b"cache input").unwrap();
    // Owned puts of bytes the cache already holds leave them cache inputs.
    assert_eq!(store.put_reader_owned(&b"cache input"[..]).unwrap(), input);
    let file = directory.path().join("state");
    fs::write(&file, b"captured state").unwrap();
    let state = put_file_owned(&store, &file);
    let imported = store.put_reader_owned(&b"imported binary"[..]).unwrap();
    let adopted = store.put_reader_owned(&b"later an input"[..]).unwrap();
    assert_eq!(store.put(b"later an input").unwrap(), adopted);
    let reused = store.put_reader_owned(&b"later a file input"[..]).unwrap();
    let source = directory.path().join("input");
    fs::write(&source, b"later a file input").unwrap();
    assert_eq!(store.put_file(&source).unwrap(), reused);
    assert_eq!(
        store.owned_objects(),
        [state.clone(), imported.clone()].into()
    );
    assert_eq!(
        store.reclaim_owned(&[imported.clone()].into()).unwrap(),
        vec![state.clone()]
    );
    assert!(store.verify(&state).is_err());
    for kept in [&imported, &input, &adopted, &reused] {
        store.verify(kept).unwrap();
    }
    // Putting reclaimed bytes again recreates an owned object.
    assert_eq!(put_file_owned(&store, &file), state);
    store.verify(&state).unwrap();
    assert!(store.owned_objects().contains(&state));
}

/// Ownership lives only in the process that created the objects: another
/// store on the same cache, such as the next server after a crash, sees
/// ordinary cache content and never reclaims it.
#[test]
fn owned_objects_outlive_their_owner_as_cache_content() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let store = ContentStore::new(&cache).with_owned_objects();
    let owned = store.put_reader_owned(&b"owned state"[..]).unwrap();
    drop(store);
    let restarted = ContentStore::new(&cache).with_owned_objects();
    assert!(restarted.owned_objects().is_empty());
    assert!(restarted
        .reclaim_owned(&Default::default())
        .unwrap()
        .is_empty());
    restarted.verify(&owned).unwrap();
    // Putting it again does not make it owned: it already exists.
    assert_eq!(
        restarted.put_reader_owned(&b"owned state"[..]).unwrap(),
        owned
    );
    assert!(restarted.owned_objects().is_empty());
}

#[test]
fn stores_without_ownership_keep_owned_puts_as_cache_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path());
    let digest = store.put_reader_owned(&b"state"[..]).unwrap();
    assert!(store.owned_objects().is_empty());
    assert!(store.reclaim_owned(&Default::default()).unwrap().is_empty());
    store.verify(&digest).unwrap();
}

#[test]
fn reclamation_never_removes_an_object_an_ordinary_put_returned() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path().join("cache")).with_owned_objects();
    for round in 0..200u32 {
        let bytes = format!("racing object {round}").into_bytes();
        let digest = std::thread::scope(|scope| {
            let input = scope.spawn(|| store.put(&bytes).unwrap());
            // Without the caller's exclusion an owned put can lose its object.
            scope.spawn(|| store.put_reader_owned(bytes.as_slice()).ok());
            scope.spawn(|| store.reclaim_owned(&Default::default()).unwrap());
            input.join().unwrap()
        });
        store.reclaim_owned(&Default::default()).unwrap();
        store.verify(&digest).unwrap();
    }
    assert!(store.owned_objects().is_empty());
}

#[test]
fn an_executable_is_copied_once_into_a_directory_while_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path().join("store"));
    let bytes = b"#!/bin/sh\nexit 0\n";
    let digest = store.put(bytes).unwrap();
    let object = directory.path().join("store/sha256").join(digest.hex());
    let away = directory.path().join("away");
    let shared = directory.path().join("shared");
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    let first = store.materialize_executable(&digest, &shared).unwrap();
    assert_eq!(mode(&first), 0o500);
    // Without the object only the existing file can satisfy a call. Clones
    // share it, as concurrent executions do, and a mode change is no
    // modification; another directory needs a copy.
    fs::rename(&object, &away).unwrap();
    fs::set_permissions(&first, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        store
            .clone()
            .materialize_executable(&digest, &shared)
            .unwrap(),
        first
    );
    assert!(store
        .materialize_executable(&digest, &directory.path().join("other"))
        .is_err());
    fs::rename(&away, &object).unwrap();

    // A changed file is replaced with the retained bytes, already executable.
    fs::write(&first, b"changed by a backend").unwrap();
    assert_eq!(
        store.materialize_executable(&digest, &shared).unwrap(),
        first
    );
    assert_eq!(
        (fs::read(&first).unwrap(), mode(&first)),
        (bytes.to_vec(), 0o500)
    );

    // So is a removed one.
    fs::remove_file(&first).unwrap();
    assert_eq!(
        store.materialize_executable(&digest, &shared).unwrap(),
        first
    );
    assert_eq!(
        (fs::read(&first).unwrap(), mode(&first)),
        (bytes.to_vec(), 0o500)
    );
}

#[test]
fn an_intact_executable_another_process_left_is_kept_and_other_bytes_replaced() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let directory = tempfile::tempdir().unwrap();
    let bytes = b"#!/bin/sh\nexit 0\n";
    let shared = directory.path().join("shared");
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    let inode = |path: &std::path::Path| fs::metadata(path).unwrap().ino();
    let earlier = ContentStore::new(directory.path().join("store"));
    let digest = earlier.put(bytes).unwrap();
    let path = earlier.materialize_executable(&digest, &shared).unwrap();
    let kept = inode(&path);
    // A later process (a store without this one's memory) keeps the same
    // file, so macOS does not assess a new one.
    let later = ContentStore::new(directory.path().join("store"));
    assert_eq!(
        later.materialize_executable(&digest, &shared).unwrap(),
        path
    );
    assert_eq!((inode(&path), mode(&path)), (kept, 0o500));
    // An intact copy at a mode other than the one published is replaced,
    // at the published mode.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let fresh = ContentStore::new(directory.path().join("store"));
    assert_eq!(
        fresh.materialize_executable(&digest, &shared).unwrap(),
        path
    );
    assert_ne!(inode(&path), kept);
    assert_eq!(
        (fs::read(&path).unwrap(), mode(&path)),
        (bytes.to_vec(), 0o500)
    );
    // Other bytes under the name, at the published mode, are replaced by
    // the retained bytes.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&path, b"#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
    let replaced = ContentStore::new(directory.path().join("store"));
    assert_eq!(
        replaced.materialize_executable(&digest, &shared).unwrap(),
        path
    );
    assert_eq!(
        (fs::read(&path).unwrap(), mode(&path)),
        (bytes.to_vec(), 0o500)
    );
    // So is the unexecutable copy `materialize` publishes under the name.
    let plain = directory.path().join("plain");
    let copy = replaced.materialize(&digest, &plain).unwrap();
    assert_eq!(mode(&copy) & 0o100, 0);
    assert_eq!(
        replaced.materialize_executable(&digest, &plain).unwrap(),
        copy
    );
    assert_eq!(
        (fs::read(&copy).unwrap(), mode(&copy)),
        (bytes.to_vec(), 0o500)
    );
}

#[test]
fn only_copies_of_held_objects_stay_in_an_executables_directory() {
    let directory = tempfile::tempdir().unwrap();
    let shared = directory.path().join("shared");
    let store = ContentStore::new(directory.path().join("store"));
    // A missing directory has nothing to remove.
    store.remove_unheld_executables(&shared).unwrap();
    let held = store.put(b"held").unwrap();
    let kept = store.materialize_executable(&held, &shared).unwrap();
    let inode = fs::metadata(&kept).unwrap().ino();
    // The copy of an object the store no longer holds, and a temporary copy
    // a killed process left.
    let reclaimed = shared.join(ContentDigest::of(b"reclaimed").hex());
    let unfinished = shared.join(".tmpAbCdEf");
    fs::write(&reclaimed, b"reclaimed").unwrap();
    fs::write(&unfinished, b"hel").unwrap();
    // Anything this did not write stays: another file, a directory, and a
    // digest-named directory.
    let other = shared.join("backup.seedbox");
    fs::write(&other, b"keep").unwrap();
    fs::create_dir(shared.join("notes")).unwrap();
    fs::create_dir(shared.join(ContentDigest::of(b"dir").hex())).unwrap();
    store.remove_unheld_executables(&shared).unwrap();
    assert_eq!(fs::metadata(&kept).unwrap().ino(), inode);
    assert!(!reclaimed.exists() && !unfinished.exists());
    assert_eq!(fs::read(&other).unwrap(), b"keep");
    assert_eq!(fs::read_dir(&shared).unwrap().count(), 4);
    // A link in place of the directory is refused, and what it names stays.
    let linked = directory.path().join("linked");
    std::os::unix::fs::symlink(&shared, &linked).unwrap();
    assert!(store.remove_unheld_executables(&linked).is_err());
    assert_eq!(fs::read_dir(&shared).unwrap().count(), 4);
}

#[test]
fn reusing_a_cached_object_adopts_it_and_ignores_session_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let store = ContentStore::with_ephemeral_evidence(&cache, directory.path().join("session"))
        .with_owned_objects();
    // Absent, and present only as session evidence: the caller must put it.
    assert!(!store.reuse_cached(&ContentDigest::of(b"absent")).unwrap());
    let evidence = store.put_unsynced(b"evidence bytes").unwrap();
    assert!(!store.reuse_cached(&evidence).unwrap());
    // An owned cache object becomes an ordinary input that reclaiming keeps.
    let owned = store.put_reader_owned(&b"owned bytes"[..]).unwrap();
    assert!(store.reuse_cached(&owned).unwrap());
    assert!(store.owned_objects().is_empty());
    assert!(store.reclaim_owned(&Default::default()).unwrap().is_empty());
    store.verify(&owned).unwrap();
    // A corrupt cache object is an integrity error, never repaired.
    fs::write(cache.join("sha256").join(owned.hex()), b"corrupt").unwrap();
    assert!(ContentStore::new(&cache).reuse_cached(&owned).is_err());
    // Putting an open file hashes it through that descriptor from its start.
    let path = directory.path().join("input");
    fs::write(&path, b"opened input").unwrap();
    let mut file = fs::File::open(&path).unwrap();
    std::io::Read::read_exact(&mut file, &mut [0; 3]).unwrap();
    assert_eq!(
        store
            .put_open_file_observed(&mut file, &mut |_| Ok(()))
            .unwrap(),
        ContentDigest::of(b"opened input")
    );
}
