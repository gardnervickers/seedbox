use super::*;
use std::{cell::Cell, rc::Rc, sync::mpsc, thread};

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
                assert_eq!(at, Hook::Promoted);
                // A coarse filesystem clock can give the link the ctime the
                // object already had. Change the mode and back until the
                // ctime moves, as the link would on a finer clock.
                let metadata = || fs::metadata(&cached).unwrap();
                let mode = metadata().permissions().mode() & 0o7777;
                for next in [mode ^ 0o200, mode].into_iter().cycle() {
                    if next == mode && Stamp::of_metadata(&metadata()).ctime != trusted.ctime {
                        break;
                    }
                    fs::set_permissions(&cached, fs::Permissions::from_mode(next)).unwrap();
                }
                pause.send(()).unwrap();
                // Until the copy is at its last check, or done.
                resumed.recv().unwrap();
            });
            started.recv().unwrap();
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
                paused.recv().unwrap();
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
