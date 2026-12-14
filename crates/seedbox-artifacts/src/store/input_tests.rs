use super::*;

fn hashed() -> u64 {
    HASHED.with(|hashed| hashed.get())
}

fn inode(path: &Path) -> (u64, u64) {
    let metadata = fs::metadata(path).unwrap();
    (metadata.dev(), metadata.ino())
}

#[test]
fn inputs_link_the_object_and_keep_it_trusted() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path().join("store"));
    let digest = store.put(b"retained boot archive").unwrap();
    let object = store.path(&digest);
    let before = hashed();
    let first = store
        .materialize_input(&digest, &directory.path().join("a/inputs"))
        .unwrap();
    // The link changed the object's ctime; the store recorded that, so a
    // second attempt links without hashing.
    let second = store
        .materialize_input(&digest, &directory.path().join("b/inputs"))
        .unwrap();
    assert_eq!(hashed(), before, "a trusted object is linked unhashed");
    assert_eq!(inode(&first), inode(&object));
    assert_eq!(inode(&second), inode(&object));
    assert_eq!(fs::metadata(&object).unwrap().nlink(), 3);
    assert_eq!(fs::read(&second).unwrap(), b"retained boot archive");
    store.verify(&digest).unwrap();
    assert_eq!(hashed(), before);
}

#[test]
fn removing_linked_inputs_keeps_the_object_trusted() {
    let directory = tempfile::tempdir().unwrap();
    let store = ContentStore::new(directory.path().join("store"));
    let digest = store.put(b"retained boot archive").unwrap();
    let inputs = directory.path().join("attempt/inputs");
    let linked = store.materialize_input(&digest, &inputs).unwrap();
    // A copy and an unrelated file stay for the caller.
    let other = directory.path().join("other");
    let copy = store.materialize(&digest, &other).unwrap();
    fs::rename(&copy, inputs.join("copy")).unwrap();
    let copy = store.materialize(&digest, &other).unwrap();
    let before = hashed();
    store.remove_inputs(&inputs).unwrap();
    store.remove_inputs(&other).unwrap();
    assert!(!linked.exists());
    assert!(inputs.join("copy").exists());
    assert!(copy.exists(), "a copy named by its digest is not a link");
    assert_eq!(fs::metadata(store.path(&digest)).unwrap().nlink(), 1);
    // The next attempt links the object without hashing it again.
    store
        .materialize_input(&digest, &directory.path().join("next/inputs"))
        .unwrap();
    assert_eq!(hashed(), before);
    // A missing directory has nothing to remove.
    store
        .remove_inputs(&directory.path().join("missing"))
        .unwrap();
}

#[test]
fn an_object_this_process_has_not_hashed_is_hashed_then_linked() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("store");
    let digest = ContentStore::new(&root)
        .put(b"retained boot archive")
        .unwrap();
    // Another process: it trusts nothing yet.
    let store = ContentStore::new(&root);
    let before = hashed();
    let path = store
        .materialize_input(&digest, &directory.path().join("inputs"))
        .unwrap();
    assert_eq!(hashed() - before, b"retained boot archive".len() as u64);
    assert_eq!(inode(&path), inode(&store.path(&digest)));
}

#[test]
fn a_changed_object_is_refused_and_an_input_is_never_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("store");
    let store = ContentStore::new(&root);
    let digest = store.put(b"retained boot archive").unwrap();
    let inputs = directory.path().join("inputs");
    store.materialize_input(&digest, &inputs).unwrap();
    // A second input of the same digest in one directory fails, as
    // `materialize` does, and leaves the first.
    assert!(store.materialize_input(&digest, &inputs).is_err());
    assert_eq!(
        fs::read(inputs.join(digest.hex())).unwrap(),
        b"retained boot archive"
    );
    let other = store.put(b"another object").unwrap();
    fs::write(store.path(&other), b"corrupted object").unwrap();
    let fresh = ContentStore::new(&root);
    let elsewhere = directory.path().join("elsewhere");
    assert!(matches!(
        fresh.materialize_input(&other, &elsewhere),
        Err(Error::Integrity(_))
    ));
    assert!(!elsewhere.join(other.hex()).exists());
}
