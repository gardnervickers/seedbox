use super::*;
use sha2::Digest;
fn architecture() -> Architecture {
    // Pure shape-valid placeholder; never restored or executed.
    snapshot::fixture_architecture()
}
fn header(memory: u64) -> Capture {
    let layout = boot::RamLayout::native(memory).unwrap();
    Capture {
        memory_bytes: memory,
        layout_version: boot::LAYOUT_VERSION,
        page_bytes: PAGE_BYTES as u64,
        segments: layout
            .segments
            .iter()
            .map(|r| (r.start, r.end - r.start))
            .collect(),
        state: State {
            witness: seedbox_machine::machine::execution_evidence::chain::initial(),
            witness_origin: seedbox_machine::machine::execution_evidence::chain::initial(),
            ..State::default()
        },
        architecture: architecture(),
        block: None,
        disk_faults: None,
    }
}
fn inputs(memory: u64) -> BootInputs {
    BootInputs {
        witness: protocol::BootWitness {
            mark: None,
            boot: 0,
            initial: seedbox_machine::machine::execution_evidence::chain::initial(),
        },
        memory_bytes: memory,
        seed: 1,
        command_line: String::new(),
        policy: None,
        disk: None,
        network: None,
    }
}
/// A snapshot file whose first `stored` units are stored and the rest zero,
/// `delta` bytes longer than that.
fn file(header: &Capture, stored: u32, delta: i64) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    protocol::send(&mut file, header).unwrap();
    let units = ((header.page_bytes + header.memory_bytes) / 4096) as u32;
    let mut runs = vec![(2u8, stored), (0, units - stored)];
    runs.retain(|&(_, count)| count != 0);
    let mut list = (runs.len() as u64).to_le_bytes().to_vec();
    for (kind, count) in runs {
        list.push(kind);
        list.extend(count.to_le_bytes());
    }
    let digest = sha2::Sha256::digest(&list);
    list.extend(digest);
    file.write_all(&list).unwrap();
    for _ in 0..stored {
        file.write_all(&[0x5a; 4096]).unwrap();
    }
    let length = file.stream_position().unwrap();
    file.as_file()
        .set_len(length.checked_add_signed(delta).unwrap())
        .unwrap();
    file
}
#[test]
fn large_native_header_is_checked_without_allocating_or_reading_guest_ram() {
    let memory = 2048 << 20;
    let capture = header(memory);
    let file = file(&capture, 0, 0);
    let saved = read_snapshot(file.path(), &inputs(memory)).unwrap();
    assert_eq!(saved.capture.memory_bytes, memory);
    assert!(saved.overlays.is_empty());
    assert_eq!(saved.runs.units(), (16384 + memory) / 4096);
    assert_eq!(saved.runs.stored(), 0);
    assert_eq!(saved.file.metadata().unwrap().len(), saved.stored_start);
    assert!(read_snapshot(file.path(), &inputs(128 << 20)).is_err());
}
#[test]
fn native_size_layout_version_and_trailing_mismatch_fail_before_target_allocation() {
    let memory = 128 << 20;
    for kind in 0..7 {
        let mut capture = header(memory);
        match kind {
            0 => capture.page_bytes = 4096,
            1 => capture.layout_version = 0,
            2 => capture.segments[0].1 -= 16384,
            5 => capture.state.witness_boot = 1,
            6 => capture.state.witness_origin[0] ^= 1,
            _ => (),
        }
        let file = file(
            &capture,
            0,
            if kind == 3 {
                -1
            } else if kind == 4 {
                1
            } else {
                0
            },
        );
        assert!(
            read_snapshot(file.path(), &inputs(memory)).is_err(),
            "kind={kind}"
        );
    }
}
#[test]
fn stored_units_short_of_their_runs_are_truncated_ram() {
    let memory = 128 << 20;
    let capture = header(memory);
    let saved = read_snapshot(file(&capture, 2, 0).path(), &inputs(memory)).unwrap();
    assert_eq!(saved.runs.stored(), 2);
    assert_eq!(
        saved.file.metadata().unwrap().len(),
        saved.stored_start + 2 * 4096
    );
    match read_snapshot(file(&capture, 2, -1).path(), &inputs(memory)) {
        Err(error) => assert!(error.to_string().contains("truncated RAM"), "{error}"),
        Ok(_) => panic!("stored units one byte short were accepted"),
    }
}
