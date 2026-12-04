use super::*;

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
