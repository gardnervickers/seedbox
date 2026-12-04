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
