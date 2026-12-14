use super::Mapped;

#[test]
fn a_mapped_file_reads_as_its_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("archive");
    let bytes: Vec<u8> = (0..3 * 16384 + 5).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &bytes).unwrap();
    // SAFETY: nothing writes the file while it is mapped.
    let mapped = unsafe { Mapped::open(&path) }.unwrap();
    assert!(mapped.pointer.is_some());
    assert_eq!(&mapped[..], &bytes[..]);
    // Unlinking the file leaves the mapping readable.
    drop(directory);
    assert_eq!(&mapped[..], &bytes[..]);
}

#[test]
fn an_empty_file_is_empty_and_a_missing_one_an_error() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("empty");
    std::fs::write(&path, b"").unwrap();
    // SAFETY: nothing writes the file while it is mapped.
    let mapped = unsafe { Mapped::open(&path) }.unwrap();
    assert!(mapped.pointer.is_none());
    assert!(mapped.is_empty());
    // SAFETY: as above; the file does not exist.
    assert!(unsafe { Mapped::open(&directory.path().join("missing")) }.is_err());
}
