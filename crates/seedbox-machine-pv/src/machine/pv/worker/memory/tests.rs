use super::*;

#[test]
fn recording_returns_the_pages_written_and_leaves_tracking_as_it_was() {
    let mut memory = Memory::new(8 * GRANULE).unwrap();
    // Untracked: the pages written come back, and nothing stays recorded.
    let (result, written) = memory.recording(|ram| {
        ram.write(2 * GRANULE - 1, &[1, 2])?;
        ram.set_word(5 * GRANULE, 7);
        ram.write(GRANULE, &[3])
    });
    result.unwrap();
    assert_eq!(written, [1, 2, 5]);
    assert!(!memory.tracked());
    assert!(memory.take_dirty().is_empty());
    // Tracked: pages recorded before stay recorded, and those written while
    // recording join them.
    memory.track();
    memory.write(3 * GRANULE, &[4]).unwrap();
    let ((), written) = memory.recording(|ram| ram.set_word(6 * GRANULE, 8));
    assert_eq!(written, [6]);
    assert!(memory.tracked());
    assert_eq!(memory.take_dirty(), [3, 6]);
}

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
fn a_file_mapped_on_a_page_reads_as_its_bytes_and_writes_stay_in_ram() {
    let directory = tempfile::tempdir().unwrap();
    // Not a whole number of pages: the rest of the last page reads as zeros,
    // as RAM that was never written does.
    let (file, bytes) = archive(directory.path(), 3 * PAGE + 5);
    let mut ram = super::Memory::new(8 * PAGE).unwrap();
    ram.write(PAGE - 4, b"edge").unwrap();
    ram.write(5 * PAGE, b"after").unwrap();
    // SAFETY: nothing writes the file while it is mapped.
    assert!(unsafe { ram.map_file(PAGE, &file, bytes.len()) }.unwrap());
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
fn a_file_off_a_page_or_longer_than_its_bytes_is_left_to_the_caller() {
    let directory = tempfile::tempdir().unwrap();
    let (file, bytes) = archive(directory.path(), 2 * PAGE);
    let mut ram = super::Memory::new(4 * PAGE).unwrap();
    // Off a host page; and on one, but the file goes on past these bytes,
    // which a mapping would show to the end of its last page.
    for (offset, length) in [(100, bytes.len()), (PAGE, PAGE + 3)] {
        // SAFETY: nothing writes the file while it is mapped.
        assert!(!unsafe { ram.map_file(offset, &file, length) }.unwrap());
    }
    // SAFETY: no other borrow of the mapping; nothing was mapped.
    assert!(unsafe { ram.bytes() }.iter().all(|b| *b == 0));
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
        let error = unsafe { ram.map_file(offset, &file, length) }.unwrap_err();
        assert!(
            error.to_string().contains("shorter") || error.to_string().contains("outside"),
            "{error}"
        );
    }
    // SAFETY: no other borrow of the mapping; nothing was placed.
    assert!(unsafe { ram.bytes() }.iter().all(|b| *b == 0));
}

#[test]
fn a_privatized_page_keeps_its_bytes_and_leaves_the_file_alone() {
    let directory = tempfile::tempdir().unwrap();
    let (file, bytes) = archive(directory.path(), 2 * PAGE);
    let mut ram = super::Memory::new(4 * PAGE).unwrap();
    // SAFETY: nothing writes the file while it is mapped.
    assert!(unsafe { ram.map_file(PAGE, &file, bytes.len()) }.unwrap());
    ram.track();
    ram.privatize(PAGE + 100);
    ram.privatize(2 * PAGE + 5);
    // SAFETY: no other borrow of the mapping.
    assert_eq!(&unsafe { ram.bytes() }[PAGE..3 * PAGE], &bytes[..]);
    // A write is recorded for each tracked page, as the guest's would be.
    let granule = |offset: usize| (offset / super::GRANULE) as u32;
    assert_eq!(
        ram.take_dirty(),
        [granule(PAGE + 100), granule(2 * PAGE + 5)]
    );
    let mut on_disk = vec![0; bytes.len()];
    std::os::unix::fs::FileExt::read_exact_at(&file, &mut on_disk, 0).unwrap();
    assert_eq!(on_disk, bytes);
}
