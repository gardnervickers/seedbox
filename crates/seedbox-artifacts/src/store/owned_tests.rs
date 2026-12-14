use super::*;
use seedbox_test_time::HangGuard;
use std::{cell::Cell, rc::Rc, sync::mpsc, thread, time::Duration};

/// Containment for every wait in these tests: each ends on an event a
/// thread of the test sends, well within this on a loaded host.
fn guard(reason: &str) -> HangGuard {
    HangGuard::new(reason, Duration::from_secs(60))
}

/// Change `path`'s mode and back until its ctime is no longer `ctime`, as a
/// link does on a fine filesystem clock: a coarse one can give the first
/// change the ctime the file already had.
fn move_ctime(path: &Path, ctime: (i64, i64)) {
    let metadata = || fs::metadata(path).unwrap();
    let mode = metadata().permissions().mode() & 0o7777;
    let mut modes = [mode ^ 0o200, mode].into_iter().cycle();
    guard("a mode change moves the ctime")
        .wait_for(|| {
            let next = modes.next().unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(next)).unwrap();
            (next == mode && Stamp::of_metadata(&metadata()).ctime != ctime).then_some(())
        })
        .unwrap();
}

/// Runs `hook` before its first write.
struct BeforeFirstWrite<F: FnOnce()> {
    written: Vec<u8>,
    hook: Option<F>,
}

impl<F: FnOnce()> Write for BeforeFirstWrite<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(hook) = self.hook.take() {
            hook();
        }
        self.written.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn set_hook(hook: impl FnMut(Hook) + 'static) {
    HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

/// A copy that ends after a promotion has linked and unlinked its object,
/// but before the promotion records the stamp that leaves, waits for that
/// record and stands, rather than reporting the object changed.
#[test]
fn a_copy_ending_inside_a_promotion_waits_for_its_record() {
    let root = tempfile::tempdir().unwrap();
    let store =
        ContentStore::new(root.path().join("cache")).with_owned_objects(root.path().join("owned"));
    let bytes = vec![7u8; 256 * 1024];
    let digest = store.put_reader_owned(bytes.as_slice()).unwrap();
    store.verify(&digest).unwrap();
    let trusted = store.lock()[&digest];
    let cached = store.path(&digest);
    let (start, started) = mpsc::channel();
    let (pause, paused) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    let rechecked = Rc::new(Cell::new(false));
    let promoting = &store;
    thread::scope(|scope| {
        let promotion = scope.spawn(move || {
            set_hook(move |at| {
                if at != Hook::Promoted {
                    return;
                }
                move_ctime(&cached, trusted.ctime);
                pause.send(()).unwrap();
                // Until the copy is at its last check, or done.
                guard("the copy rechecks or ends").recv(&resumed).unwrap();
            });
            guard("the copy starts").recv(&started).unwrap();
            promoting.promote_owned()
        });
        let at_check = resume.clone();
        let seen = rechecked.clone();
        set_hook(move |at| {
            assert_eq!(at, Hook::Rechecking);
            seen.set(true);
            at_check.send(()).unwrap();
        });
        let mut output = BeforeFirstWrite {
            written: Vec::new(),
            hook: Some(|| {
                start.send(()).unwrap();
                guard("the promotion pauses").recv(&paused).unwrap();
            }),
        };
        let copied = store.copy_to(&digest, &mut output);
        HOOK.with(|slot| slot.borrow_mut().take());
        // A copy that did not wait has not let the promotion go.
        let _ = resume.send(());
        assert_eq!(promotion.join().unwrap().unwrap(), vec![digest.clone()]);
        copied.unwrap();
        assert_eq!(output.written, bytes);
    });
    assert!(rechecked.get());
    assert!(store.owned_objects().unwrap().is_empty());
}

/// Steps of the reader threads in
/// `a_copy_outlives_a_materialization_that_saw_the_same_promotion`.
#[derive(Debug, PartialEq)]
enum Step {
    ExportStarted,
    RestoreCopied,
    RestoreHashing,
    RestoreDone,
}

/// A checkpoint export streams a trusted object while a restore copies it
/// and a project preparation promotes it. The restore sees the promotion's
/// ctime change: it takes it for the promotion's, as `copy_to` does, and
/// neither hashes again nor forgets the stamp the promotion recorded, so the
/// export, which ends while the restore would have been hashing, stands.
#[test]
fn a_copy_outlives_a_materialization_that_saw_the_same_promotion() {
    let root = tempfile::tempdir().unwrap();
    let store =
        ContentStore::new(root.path().join("cache")).with_owned_objects(root.path().join("owned"));
    let bytes = vec![5u8; 256 * 1024];
    let digest = store.put_reader_owned(bytes.as_slice()).unwrap();
    store.verify(&digest).unwrap();
    let trusted = store.lock()[&digest];
    let (step, steps) = mpsc::channel();
    let (go_export, export_may) = mpsc::channel();
    let (go_restore, restore_may) = mpsc::channel::<()>();
    let restored = root.path().join("restore");
    thread::scope(|scope| {
        let export_step = step.clone();
        let export = scope.spawn(|| {
            let mut output = BeforeFirstWrite {
                written: Vec::new(),
                hook: Some(move || {
                    export_step.send(Step::ExportStarted).unwrap();
                    guard("the export may end").recv(&export_may).unwrap();
                }),
            };
            store.copy_to(&digest, &mut output).map(|()| output.written)
        });
        let restore_step = step.clone();
        let restore = scope.spawn(|| {
            set_hook(move |at| {
                let at = match at {
                    Hook::Copied => Step::RestoreCopied,
                    Hook::Hashing => Step::RestoreHashing,
                    _ => return,
                };
                restore_step.send(at).unwrap();
                guard("the restore may go on").recv(&restore_may).unwrap();
            });
            let copy = store.materialize(&digest, &restored);
            HOOK.with(|slot| slot.borrow_mut().take());
            step.send(Step::RestoreDone).unwrap();
            copy
        });
        let mut started = [
            guard("the export starts").recv(&steps).unwrap(),
            guard("the restore copies").recv(&steps).unwrap(),
        ];
        started.sort_by_key(|step| *step != Step::ExportStarted);
        assert_eq!(started, [Step::ExportStarted, Step::RestoreCopied]);
        // The preparation's ordinary put promotes the object; its link moves
        // the ctime both readers trusted.
        let cached = store.path(&digest);
        set_hook(move |at| {
            if at == Hook::Promoted {
                move_ctime(&cached, trusted.ctime);
            }
        });
        assert_eq!(store.put(&bytes).unwrap(), digest);
        HOOK.with(|slot| slot.borrow_mut().take());
        assert_ne!(store.lock()[&digest], trusted);
        go_restore.send(()).unwrap();
        // Done, or paused before hashing again: the export ends meanwhile.
        let restoring = guard("the restore ends or hashes").recv(&steps).unwrap();
        go_export.send(()).unwrap();
        let exported = export.join().unwrap();
        if restoring == Step::RestoreHashing {
            go_restore.send(()).unwrap();
        }
        let path = restore.join().unwrap().unwrap();
        assert_eq!(exported.unwrap(), bytes);
        assert_eq!(restoring, Step::RestoreDone);
        assert_eq!(fs::read(path).unwrap(), bytes);
    });
    assert!(store.owned_objects().unwrap().is_empty());
}

/// A verification that hashes an object between its promotion's link and
/// unlink saw a stamp the object no longer has once the promotion recorded
/// its own: it leaves that record, so a copy that trusted the object before
/// the promotion stands.
#[test]
fn a_verification_inside_a_promotion_keeps_the_promotions_record() {
    let root = tempfile::tempdir().unwrap();
    let store =
        ContentStore::new(root.path().join("cache")).with_owned_objects(root.path().join("owned"));
    let bytes = vec![3u8; 256 * 1024];
    let digest = store.put_reader_owned(bytes.as_slice()).unwrap();
    store.verify(&digest).unwrap();
    let trusted = store.lock()[&digest];
    let cached = store.path(&digest);
    let (export_started, export_running) = mpsc::channel();
    let (go_export, export_may) = mpsc::channel();
    let (start_verifier, verifier_may_start) = mpsc::channel();
    let (verifier_hashed, hashed) = mpsc::channel();
    let (go_verifier, verifier_may) = mpsc::channel::<()>();
    thread::scope(|scope| {
        let export = scope.spawn(|| {
            let mut output = BeforeFirstWrite {
                written: Vec::new(),
                hook: Some(move || {
                    export_started.send(()).unwrap();
                    guard("the export may end").recv(&export_may).unwrap();
                }),
            };
            store.copy_to(&digest, &mut output).map(|()| output.written)
        });
        let (verifying, object) = (&store, &digest);
        let verifier = scope.spawn(move || {
            set_hook(move |at| {
                if at == Hook::Hashed {
                    verifier_hashed.send(()).unwrap();
                    guard("the verifier may record")
                        .recv(&verifier_may)
                        .unwrap();
                }
            });
            guard("the promotion links")
                .recv(&verifier_may_start)
                .unwrap();
            let verified = verifying.verify(object);
            HOOK.with(|slot| slot.borrow_mut().take());
            verified
        });
        guard("the export starts").recv(&export_running).unwrap();
        // The preparation's ordinary put promotes the object. Between its
        // link and unlink, the verifier hashes the linked file.
        let linked = Rc::new(Cell::new(trusted.ctime));
        let seen = linked.clone();
        let path = cached.clone();
        set_hook(move |at| match at {
            Hook::Linked => {
                move_ctime(&path, trusted.ctime);
                seen.set(Stamp::of_metadata(&fs::metadata(&path).unwrap()).ctime);
                start_verifier.send(()).unwrap();
                guard("the verifier hashes").recv(&hashed).unwrap();
            }
            Hook::Promoted => move_ctime(&path, seen.get()),
            _ => {}
        });
        assert_eq!(store.put(&bytes).unwrap(), digest);
        HOOK.with(|slot| slot.borrow_mut().take());
        let promoted = Stamp::of_metadata(&fs::metadata(&cached).unwrap());
        assert_ne!(promoted.ctime, linked.get());
        assert_eq!(store.lock()[&digest], promoted);
        go_verifier.send(()).unwrap();
        let verified = verifier.join().unwrap();
        let recorded = store.lock()[&digest];
        go_export.send(()).unwrap();
        let exported = export.join().unwrap();
        verified.unwrap();
        assert_eq!(recorded, promoted);
        assert_eq!(exported.unwrap(), bytes);
    });
}

/// A verification of a session evidence copy that ends after an owned
/// object with the same bytes was published and promoted does not record
/// the evidence copy's stamp over the promotion's: reads are served from the
/// promoted file, so a copy that trusted it stands.
#[test]
fn a_verification_of_a_shadowed_evidence_copy_keeps_the_promotions_record() {
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::with_ephemeral_evidence(
        root.path().join("cache"),
        root.path().join("evidence"),
    )
    .with_owned_objects(root.path().join("owned"));
    let bytes = vec![9u8; 256 * 1024];
    // A run's evidence with these bytes, no longer trusted: an owned object
    // with the same bytes was put and reclaimed.
    let digest = store.put_unsynced(&bytes).unwrap();
    assert_eq!(store.put_reader_owned(bytes.as_slice()).unwrap(), digest);
    assert_eq!(
        store.reclaim_owned(&Default::default()).unwrap(),
        std::slice::from_ref(&digest)
    );
    assert!(!store.lock().contains_key(&digest));
    let cached = store.path(&digest);
    let (verifier_hashed, hashed) = mpsc::channel();
    let (go_verifier, verifier_may) = mpsc::channel::<()>();
    let (start_export, export_may_start) = mpsc::channel::<()>();
    let (export_started, export_running) = mpsc::channel();
    let (go_export, export_may) = mpsc::channel();
    thread::scope(|scope| {
        let (verifying, object) = (&store, &digest);
        // Hashes the evidence copy, the only one there is.
        let verifier = scope.spawn(move || {
            set_hook(move |at| {
                if at == Hook::Hashed {
                    verifier_hashed.send(()).unwrap();
                    guard("the verifier may record")
                        .recv(&verifier_may)
                        .unwrap();
                }
            });
            let verified = verifying.verify(object);
            HOOK.with(|slot| slot.borrow_mut().take());
            verified
        });
        guard("the verifier hashes").recv(&hashed).unwrap();
        // An import publishes the same bytes as an owned object, and an
        // export starts copying it, trusted.
        assert_eq!(store.put_reader_owned(bytes.as_slice()).unwrap(), digest);
        let trusted = store.lock()[&digest];
        let export = scope.spawn(move || {
            guard("the export may start")
                .recv(&export_may_start)
                .unwrap();
            let mut output = BeforeFirstWrite {
                written: Vec::new(),
                hook: Some(move || {
                    export_started.send(()).unwrap();
                    guard("the export may end").recv(&export_may).unwrap();
                }),
            };
            verifying
                .copy_to(object, &mut output)
                .map(|()| output.written)
        });
        start_export.send(()).unwrap();
        guard("the export starts").recv(&export_running).unwrap();
        // A preparation's ordinary put promotes it.
        let path = cached.clone();
        set_hook(move |at| {
            if at == Hook::Promoted {
                move_ctime(&path, trusted.ctime);
            }
        });
        assert_eq!(store.put(&bytes).unwrap(), digest);
        HOOK.with(|slot| slot.borrow_mut().take());
        let promoted = Stamp::of_metadata(&fs::metadata(&cached).unwrap());
        assert_eq!(store.lock()[&digest], promoted);
        go_verifier.send(()).unwrap();
        let verified = verifier.join().unwrap();
        let recorded = store.lock()[&digest];
        go_export.send(()).unwrap();
        let exported = export.join().unwrap();
        verified.unwrap();
        assert_eq!(recorded, promoted);
        assert_eq!(exported.unwrap(), bytes);
    });
}

/// A reader that misses the cache just before a promotion links an object
/// there, and the owned store just after it unlinks it, finds the object on
/// its second look at the cache.
#[test]
fn a_lookup_across_a_promotion_finds_the_object() {
    let root = tempfile::tempdir().unwrap();
    let store =
        ContentStore::new(root.path().join("cache")).with_owned_objects(root.path().join("owned"));
    let digest = store.put_reader_owned(&b"moving"[..]).unwrap();
    let owned = store.owned.clone().unwrap();
    let mut looks = Vec::new();
    let found = store
        .locate(&digest, |path| {
            let result = fs::read(path);
            if looks.is_empty() {
                let _lock = owned.lock();
                store.promote(&owned, &digest).unwrap();
            }
            looks.push(path.to_owned());
            result
        })
        .unwrap();
    assert_eq!(found, b"moving");
    assert_eq!(
        looks,
        [
            store.path(&digest),
            owned.path(&digest),
            store.path(&digest)
        ]
    );
}

/// An attempt input links an owned object from where it was found: no
/// promotion can move it between the choice and the link, and the input is
/// the object.
#[test]
fn an_owned_object_is_linked_as_an_input_where_it_was_found() {
    let root = tempfile::tempdir().unwrap();
    let store =
        ContentStore::new(root.path().join("cache")).with_owned_objects(root.path().join("owned"));
    let digest = store.put_reader_owned(&b"owned input"[..]).unwrap();
    let owned = store.owned.clone().unwrap();
    let held = Rc::new(Cell::new(false));
    let seen = held.clone();
    let checked = owned.clone();
    set_hook(move |at| {
        assert_eq!(at, Hook::Sourced);
        seen.set(matches!(
            checked.lock.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
    });
    let inputs = root.path().join("inputs");
    let input = store.materialize_input(&digest, &inputs);
    HOOK.with(|slot| slot.borrow_mut().take());
    let input = input.unwrap();
    assert!(held.get());
    let linked = fs::metadata(&input).unwrap();
    let object = fs::metadata(owned.path(&digest)).unwrap();
    assert_eq!((linked.dev(), linked.ino()), (object.dev(), object.ino()));
    // Promoted while linked, the object keeps its trust when the input goes.
    store.promote_owned().unwrap();
    store.remove_inputs(&inputs).unwrap();
    assert!(store.lock().contains_key(&digest));
}
