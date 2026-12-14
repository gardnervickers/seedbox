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

/// Write `bytes` over the file at `path` in place, then put back its
/// modification time: only its ctime shows the edit. Some filesystems update
/// ctime on coarse ticks, so this observes the change before returning.
fn edit_keeping_length_and_mtime(path: &std::path::Path, bytes: &[u8]) {
    let original = fs::metadata(path).unwrap();
    assert_eq!(original.len(), bytes.len() as u64);
    let original_modified = original.modified().unwrap();
    let original_changed = (original.ctime(), original.ctime_nsec());
    fs::write(path, bytes).unwrap();
    let file = fs::File::options().write(true).open(path).unwrap();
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
}

#[test]
fn cached_verification_rejects_same_length_edits_and_replaced_objects() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path());
    let digest = store.put(b"original").unwrap();
    let object = directory.path().join("sha256").join(digest.hex());
    store.clone().verify(&digest).unwrap();

    // Exercise ctime invalidation with mtime and length unchanged, checking
    // the shared cache populated by put().
    edit_keeping_length_and_mtime(&object, b"modified");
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

/// The digest-named files in `directory/sha256`.
fn objects(directory: &std::path::Path) -> std::collections::BTreeSet<String> {
    fs::read_dir(directory.join("sha256")).map_or_else(
        |_| Default::default(),
        |entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        },
    )
}

#[test]
fn owned_objects_are_reclaimable_until_reused_as_cache_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let session = directory.path().join("owned");
    let store = ContentStore::new(&cache).with_owned_objects(&session);
    let input = store.put(b"cache input").unwrap();
    // Owned puts of bytes the cache already holds leave them cache inputs.
    assert_eq!(store.put_reader_owned(&b"cache input"[..]).unwrap(), input);
    let file = directory.path().join("state");
    fs::write(&file, b"captured state").unwrap();
    let state = put_file_owned(&store, &file);
    let imported = store.put_reader_owned(&b"imported binary"[..]).unwrap();
    // An ordinary put of an owned object promotes it into the cache.
    let adopted = store.put_reader_owned(&b"later an input"[..]).unwrap();
    assert_eq!(store.put(b"later an input").unwrap(), adopted);
    let reused = store.put_reader_owned(&b"later a file input"[..]).unwrap();
    let source = directory.path().join("input");
    fs::write(&source, b"later a file input").unwrap();
    assert_eq!(store.put_file(&source).unwrap(), reused);
    assert_eq!(
        store.owned_objects().unwrap(),
        [state.clone(), imported.clone()].into()
    );
    // Owned objects live in the owned directory only; promoted ones moved.
    assert_eq!(
        objects(&session),
        [state.hex().to_owned(), imported.hex().to_owned()].into()
    );
    assert_eq!(
        objects(&cache),
        [&input, &adopted, &reused]
            .map(|digest| digest.hex().to_owned())
            .into()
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
    assert!(store.owned_objects().unwrap().contains(&state));
}

/// Owned objects live in their owner's directory: once it is removed, as a
/// crashed server's session is by the next start, they are gone, and the
/// next store on the same cache never saw them.
#[test]
fn owned_objects_go_with_their_owners_directory() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let first = directory.path().join("session-1");
    let store = ContentStore::new(&cache).with_owned_objects(&first);
    let input = store.put(b"cache input").unwrap();
    let owned = store.put_reader_owned(&b"owned state"[..]).unwrap();
    drop(store);
    fs::remove_dir_all(&first).unwrap();
    let restarted =
        ContentStore::new(&cache).with_owned_objects(directory.path().join("session-2"));
    assert!(restarted.owned_objects().unwrap().is_empty());
    assert!(restarted.verify(&owned).is_err());
    restarted.verify(&input).unwrap();
    assert_eq!(objects(&cache), [input.hex().to_owned()].into());
}

/// A graceful stop promotes what is still owned into the cache, where the
/// next store finds it as ordinary content. An object the cache already
/// holds keeps the cache's copy; a promotion that fails says which object
/// and leaves it owned.
#[test]
fn promotion_makes_owned_objects_cache_content() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let session = directory.path().join("session");
    let store = ContentStore::new(&cache).with_owned_objects(&session);
    let kept = store.put_reader_owned(&b"named state"[..]).unwrap();
    let both = store.put_reader_owned(&b"also an input"[..]).unwrap();
    // Another writer of the cache (a store without ownership) holds it too.
    let plain = ContentStore::new(&cache);
    assert_eq!(plain.put(b"also an input").unwrap(), both);
    // Trusted before, trusted after: a promotion is a link, not a copy.
    store.verify(&kept).unwrap();
    let mut promoted = store.promote_owned().unwrap();
    promoted.sort();
    let mut expected = vec![kept.clone(), both.clone()];
    expected.sort();
    assert_eq!(promoted, expected);
    assert!(store.owned_objects().unwrap().is_empty());
    assert!(objects(&session).is_empty());
    store.verify(&kept).unwrap();
    fs::remove_dir_all(&session).unwrap();
    let next = ContentStore::new(&cache).with_owned_objects(directory.path().join("next"));
    assert_eq!(next.read(&kept).unwrap(), b"named state");
    assert_eq!(next.read(&both).unwrap(), b"also an input");
    assert!(next.reclaim_owned(&Default::default()).unwrap().is_empty());

    // A directory in the object's place fails its link, whoever runs this.
    let stuck = next.put_reader_owned(&b"cannot move"[..]).unwrap();
    let objects_directory = cache.join("sha256");
    fs::create_dir(objects_directory.join(stuck.hex())).unwrap();
    let error = next.promote_owned().unwrap_err().to_string();
    fs::remove_dir(objects_directory.join(stuck.hex())).unwrap();
    assert!(
        error.contains(&format!("promoting owned object {}", stuck.hex())),
        "{error}"
    );
    assert_eq!(next.owned_objects().unwrap(), [stuck.clone()].into());
    assert_eq!(next.read(&stuck).unwrap(), b"cannot move");
    assert_eq!(next.promote_owned().unwrap(), vec![stuck.clone()]);
    assert_eq!(
        ContentStore::new(&cache).read(&stuck).unwrap(),
        b"cannot move"
    );

    // One object that cannot move does not keep the others owned.
    let blocked = next.put_reader_owned(&b"blocked"[..]).unwrap();
    let movable = next.put_reader_owned(&b"movable"[..]).unwrap();
    fs::create_dir(objects_directory.join(blocked.hex())).unwrap();
    let error = next.promote_owned().unwrap_err().to_string();
    assert!(
        error.contains(&format!("promoting owned object {}", blocked.hex())),
        "{error}"
    );
    assert_eq!(next.owned_objects().unwrap(), [blocked.clone()].into());
    assert_eq!(
        ContentStore::new(&cache).read(&movable).unwrap(),
        b"movable"
    );
    fs::remove_dir(objects_directory.join(blocked.hex())).unwrap();
    next.promote_owned().unwrap();

    // A corrupt cache copy does not replace an intact owned one: the
    // promotion fails and the owned copy stays until the cache's is gone.
    let guarded = next.put_reader_owned(&b"guarded state"[..]).unwrap();
    let corrupt = objects_directory.join(guarded.hex());
    fs::write(&corrupt, b"guarded stat!").unwrap();
    let error = next.promote_owned().unwrap_err().to_string();
    assert!(
        error.contains(&format!("promoting owned object {}", guarded.hex()))
            && error.contains("corrupt"),
        "{error}"
    );
    assert_eq!(next.owned_objects().unwrap(), [guarded.clone()].into());
    fs::remove_file(&corrupt).unwrap();
    assert_eq!(next.promote_owned().unwrap(), vec![guarded.clone()]);
    assert_eq!(
        ContentStore::new(&cache).read(&guarded).unwrap(),
        b"guarded state"
    );
}

/// An owned object edited in place, keeping its length and modification
/// time, is not promoted on the trust it had: the promotion hashes it again,
/// refuses it and keeps it owned, so the edited bytes never become the
/// cache's copy and no read or put accepts them.
#[test]
fn a_promotion_hashes_an_owned_object_edited_in_place() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let session = directory.path().join("session");
    let store = ContentStore::new(&cache).with_owned_objects(&session);
    let digest = store.put_reader_owned(&b"original"[..]).unwrap();
    store.verify(&digest).unwrap();
    edit_keeping_length_and_mtime(&session.join("sha256").join(digest.hex()), b"modified");
    // An ordinary put of the original bytes promotes the object first.
    let error = store.put(b"original").unwrap_err().to_string();
    assert!(
        error.contains(&format!("promoting owned object {}", digest.hex()))
            && error.contains("corrupt"),
        "{error}"
    );
    assert_eq!(store.owned_objects().unwrap(), [digest.clone()].into());
    assert!(!cache.join("sha256").join(digest.hex()).exists());
    assert!(store.promote_owned().is_err());
    assert!(store.copy_to(&digest, &mut Vec::new()).is_err());
    assert!(store.read(&digest).is_err());
    // Removing the edited copy lets the original bytes in.
    assert_eq!(
        store.reclaim_owned(&Default::default()).unwrap(),
        std::slice::from_ref(&digest)
    );
    assert_eq!(store.put(b"original").unwrap(), digest);
    assert_eq!(
        ContentStore::new(&cache).read(&digest).unwrap(),
        b"original"
    );
}

/// Runs `hook` before the first write it is given.
struct BeforeFirstWrite<F: FnOnce()> {
    written: Vec<u8>,
    hook: Option<F>,
}

impl<F: FnOnce()> std::io::Write for BeforeFirstWrite<F> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Some(hook) = self.hook.take() {
            hook();
        }
        self.written.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A promotion links and unlinks an object a copy is reading, which changes
/// only its ctime: the copy stands. A changed modification time still fails
/// it, and so does a ctime change no promotion made.
#[test]
fn a_copy_survives_a_promotion_of_its_object() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let store = ContentStore::new(&cache).with_owned_objects(directory.path().join("owned"));
    let bytes = vec![7u8; 256 * 1024];
    let digest = store.put_reader_owned(bytes.as_slice()).unwrap();
    store.verify(&digest).unwrap();
    let mut output = BeforeFirstWrite {
        written: Vec::new(),
        hook: Some(|| assert_eq!(store.put(&bytes).unwrap(), digest)),
    };
    store.copy_to(&digest, &mut output).unwrap();
    assert_eq!(output.written, bytes);
    assert!(store.owned_objects().unwrap().is_empty());

    let changed = store.put(b"changed while copied").unwrap();
    let path = cache.join("sha256").join(changed.hex());
    let mut output = BeforeFirstWrite {
        written: Vec::new(),
        hook: Some(|| {
            fs::File::open(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
        }),
    };
    let error = store
        .copy_to(&changed, &mut output)
        .unwrap_err()
        .to_string();
    assert!(error.contains("changed while it was copied"), "{error}");

    let touched = store.put(b"ctime changed while copied").unwrap();
    store.verify(&touched).unwrap();
    let path = cache.join("sha256").join(touched.hex());
    let mut output = BeforeFirstWrite {
        written: Vec::new(),
        // Mode changes until the ctime shows one: a coarse filesystem clock
        // can give the first the ctime the object already had.
        hook: Some(|| {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let ctime = |path: &std::path::Path| {
                let metadata = fs::metadata(path).unwrap();
                (metadata.ctime(), metadata.ctime_nsec())
            };
            let before = ctime(&path);
            let mut modes = [0o400, 0o600].into_iter().cycle();
            HangGuard::new("a mode change moves the ctime", Duration::from_secs(30))
                .wait_for(|| {
                    let mode = modes.next().unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                    (ctime(&path) != before).then_some(())
                })
                .unwrap();
        }),
    };
    let error = store
        .copy_to(&touched, &mut output)
        .unwrap_err()
        .to_string();
    assert!(error.contains("changed while it was copied"), "{error}");
}

/// An owned put and an ordinary put of the same new bytes, at once: the
/// ordinary put may promote the owned object as soon as it is named, and
/// both still succeed.
#[test]
fn an_owned_put_racing_a_promotion_of_its_bytes_succeeds() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path().join("cache"))
        .with_owned_objects(directory.path().join("owned"));
    for round in 0..200u32 {
        let bytes = format!("promoted object {round}").into_bytes();
        let digest = std::thread::scope(|scope| {
            let owned = scope.spawn(|| store.put_reader_owned(bytes.as_slice()).unwrap());
            let input = store.put(&bytes).unwrap();
            assert_eq!(owned.join().unwrap(), input);
            input
        });
        store.verify(&digest).unwrap();
        assert!(!store.owns(&digest).unwrap());
    }
}

#[test]
fn stores_without_ownership_keep_owned_puts_as_cache_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path());
    let digest = store.put_reader_owned(&b"state"[..]).unwrap();
    assert!(store.owned_objects().unwrap().is_empty());
    assert!(store.reclaim_owned(&Default::default()).unwrap().is_empty());
    assert!(store.promote_owned().unwrap().is_empty());
    store.verify(&digest).unwrap();
}

#[test]
fn reclamation_never_removes_an_object_an_ordinary_put_returned() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path().join("cache"))
        .with_owned_objects(directory.path().join("owned"));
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
    assert!(store.owned_objects().unwrap().is_empty());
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

/// A put or record write that died before its rename leaves a `.tmp*` file;
/// the store's next exclusive owner removes those and nothing else.
#[test]
fn unfinished_writes_are_removed_and_everything_else_kept() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("cache");
    let store = ContentStore::new(&root);
    let object = store.put(b"an object").unwrap();
    let name = ContentDigest::of(b"a record");
    store.set_record(&name, &object).unwrap();
    let mut dead = Vec::new();
    for sub in ["sha256", "records"] {
        // As a writer killed between writing and renaming leaves it.
        let mut temp = tempfile::NamedTempFile::new_in(root.join(sub)).unwrap();
        std::io::Write::write_all(&mut temp, b"half written").unwrap();
        let (_, path) = temp.keep().unwrap();
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".tmp"));
        dead.push(path);
    }
    let foreign = root.join("sha256/notes.txt");
    fs::write(&foreign, b"not the store's").unwrap();
    let directory_named_like_a_temp = root.join("records/.tmp-directory");
    fs::create_dir(&directory_named_like_a_temp).unwrap();
    let elsewhere = root.join(".tmp-at-the-root");
    fs::write(&elsewhere, b"outside the object directories").unwrap();
    store.remove_unfinished_writes().unwrap();
    for path in &dead {
        assert!(!path.exists(), "{}", path.display());
    }
    for kept in [&foreign, &directory_named_like_a_temp, &elsewhere] {
        assert!(kept.exists(), "{}", kept.display());
    }
    assert_eq!(store.read(&object).unwrap(), b"an object");
    assert_eq!(store.record(&name), Some(object));
    store.remove_unfinished_writes().unwrap();
    // A store that never wrote anything has nothing to remove.
    let empty = ContentStore::new(directory.path().join("empty"));
    empty.remove_unfinished_writes().unwrap();
}

/// A cache directory that is a link fails the pass and is not listed: what
/// it names is not this cache's.
#[test]
fn a_cache_directory_that_is_a_link_is_not_cleaned() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("cache");
    let store = ContentStore::new(&root);
    store.put(b"an object").unwrap();
    // Another store's objects, linked in place of this one's records.
    let elsewhere = directory.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let theirs = elsewhere.join(".tmpTheirs");
    fs::write(&theirs, b"being written").unwrap();
    let records = root.join("records");
    let _ = fs::remove_dir_all(&records);
    std::os::unix::fs::symlink(&elsewhere, &records).unwrap();
    let ours = root.join("sha256/.tmpOurs");
    fs::write(&ours, b"half written").unwrap();
    let error = store.remove_unfinished_writes().unwrap_err().to_string();
    assert!(error.contains(&records.display().to_string()), "{error}");
    assert!(theirs.exists());
    assert!(!ours.exists());
}

/// A file that cannot be removed fails the pass with its path, but the
/// others still go.
#[test]
fn an_unfinished_write_that_cannot_be_removed_keeps_no_other() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("cache");
    let store = ContentStore::new(&root);
    let object = store.put(b"an object").unwrap();
    store
        .set_record(&ContentDigest::of(b"a record"), &object)
        .unwrap();
    let stuck = root.join("sha256/.tmpStuck");
    let removable = root.join("records/.tmpGone");
    fs::write(&stuck, b"half written").unwrap();
    fs::write(&removable, b"half written").unwrap();
    let objects = root.join("sha256");
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o500)).unwrap();
    // A privileged user writes there anyway: nothing to test.
    if fs::write(objects.join(".probe"), b"").is_ok() {
        fs::set_permissions(&objects, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let result = store.remove_unfinished_writes();
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o700)).unwrap();
    let error = result.unwrap_err().to_string();
    assert!(error.contains(&stuck.display().to_string()), "{error}");
    assert!(stuck.exists());
    assert!(!removable.exists());
    store.remove_unfinished_writes().unwrap();
    assert!(!stuck.exists());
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
fn reusing_a_cached_object_promotes_it_and_ignores_session_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let store = ContentStore::with_ephemeral_evidence(&cache, directory.path().join("session"))
        .with_owned_objects(directory.path().join("owned"));
    // Absent, and present only as session evidence: the caller must put it.
    assert!(!store.reuse_cached(&ContentDigest::of(b"absent")).unwrap());
    let evidence = store.put_unsynced(b"evidence bytes").unwrap();
    assert!(!store.reuse_cached(&evidence).unwrap());
    // An owned object becomes an ordinary input that reclaiming keeps.
    let owned = store.put_reader_owned(&b"owned bytes"[..]).unwrap();
    assert!(store.reuse_cached(&owned).unwrap());
    assert!(store.owned_objects().unwrap().is_empty());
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
