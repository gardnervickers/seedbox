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

const PAGE: usize = 16384;
fn archive(directory: &std::path::Path, length: usize) -> (std::fs::File, Vec<u8>) {
    let path = directory.join("archive");
    let bytes: Vec<u8> = (0..length)
        .map(|i| (i % 251) as u8 ^ (i >> 14) as u8)
        .collect();
    std::fs::write(&path, &bytes).unwrap();
    (std::fs::File::open(&path).unwrap(), bytes)
}

#[test]
fn a_file_placed_on_a_page_reads_as_its_bytes_and_writes_stay_in_ram() {
    let directory = tempfile::tempdir().unwrap();
    // Not a whole number of pages: the rest of the last page reads as zeros,
    // as RAM that was never written does.
    let (file, bytes) = archive(directory.path(), 3 * PAGE + 5);
    let mut ram = super::Memory::new(8 * PAGE).unwrap();
    ram.write(PAGE - 4, b"edge").unwrap();
    ram.write(5 * PAGE, b"after").unwrap();
    // SAFETY: nothing writes the file while it is mapped.
    unsafe { ram.place_file(PAGE, &file, bytes.len()) }.unwrap();
    // SAFETY: no other borrow of the mapping.
    let live = unsafe { ram.bytes() };
    assert_eq!(&live[PAGE - 4..PAGE], b"edge");
    assert_eq!(&live[PAGE..PAGE + bytes.len()], &bytes[..]);
    assert!(live[PAGE + bytes.len()..5 * PAGE].iter().all(|b| *b == 0));
    assert_eq!(&live[5 * PAGE..5 * PAGE + 5], b"after");
    // A write to a placed page changes RAM, never the file; unlinking the
    // file leaves its pages readable.
    ram.write(2 * PAGE + 7, b"guest").unwrap();
    drop(directory);
    // SAFETY: as above.
    let live = unsafe { ram.bytes() };
    assert_eq!(&live[2 * PAGE + 7..2 * PAGE + 12], b"guest");
    assert_eq!(&live[3 * PAGE..PAGE + bytes.len()], &bytes[2 * PAGE..]);
    let mut on_disk = vec![0; bytes.len()];
    std::os::unix::fs::FileExt::read_exact_at(&file, &mut on_disk, 0).unwrap();
    assert_eq!(on_disk, bytes);
}

#[test]
fn a_file_placed_off_a_page_is_read_in() {
    let directory = tempfile::tempdir().unwrap();
    let (file, bytes) = archive(directory.path(), PAGE + 9);
    let mut ram = super::Memory::new(4 * PAGE).unwrap();
    ram.write(100 + PAGE + 9, b"kept").unwrap();
    // SAFETY: nothing writes the file while it is placed.
    unsafe { ram.place_file(100, &file, bytes.len()) }.unwrap();
    // SAFETY: no other borrow of the mapping.
    let live = unsafe { ram.bytes() };
    assert_eq!(&live[100..100 + bytes.len()], &bytes[..]);
    assert_eq!(&live[100 + bytes.len()..104 + bytes.len()], b"kept");
}

#[test]
fn only_the_given_length_of_a_longer_file_is_placed() {
    let directory = tempfile::tempdir().unwrap();
    let (file, bytes) = archive(directory.path(), 2 * PAGE);
    let mut ram = super::Memory::new(4 * PAGE).unwrap();
    // SAFETY: nothing writes the file while it is placed.
    unsafe { ram.place_file(PAGE, &file, PAGE + 3) }.unwrap();
    // SAFETY: no other borrow of the mapping.
    let live = unsafe { ram.bytes() };
    assert_eq!(&live[PAGE..2 * PAGE + 3], &bytes[..PAGE + 3]);
    assert!(live[2 * PAGE + 3..].iter().all(|b| *b == 0));
}

#[test]
fn a_short_file_or_one_outside_ram_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let (file, bytes) = archive(directory.path(), 2 * PAGE);
    let mut ram = super::Memory::new(4 * PAGE).unwrap();
    for (offset, length) in [
        (PAGE, bytes.len() + 1), // longer than the file, on a page
        (100, bytes.len() + 1),  // and off one
        (3 * PAGE, bytes.len()), // past the end of RAM
        (usize::MAX, 1),         // offset overflow
    ] {
        // SAFETY: nothing writes the file while it is placed.
        let error = unsafe { ram.place_file(offset, &file, length) }.unwrap_err();
        assert!(
            error.to_string().contains("shorter") || error.to_string().contains("outside"),
            "{error}"
        );
    }
    // SAFETY: no other borrow of the mapping; nothing was placed.
    assert!(unsafe { ram.bytes() }.iter().all(|b| *b == 0));
}
