use super::*;

fn fill(value: u8) -> Vec<u8> {
    vec![value; SECTOR]
}

/// Every sector's first byte, now and after a power loss.
fn view(store: &Store) -> (Vec<u8>, Vec<u8>) {
    let first = |store: &Store| {
        (0..store.capacity())
            .map(|s| store.sector(s)[0])
            .collect::<Vec<_>>()
    };
    let mut lost = store.clone();
    lost.discard_unflushed();
    (first(store), first(&lost))
}

/// A base with nonzero data, durable and unflushed writes (some overlapping),
/// and zero writes over nonzero data.
fn sample() -> Store {
    let mut store = Store::from_image([fill(9), fill(9), fill(9), fill(9)].concat()).unwrap();
    store.write(0, &fill(1)).unwrap();
    store.write(2, &fill(0)).unwrap();
    store.flush();
    store.write(0, &fill(3)).unwrap();
    store.write(3, &fill(0)).unwrap();
    store
}

fn base() -> Store {
    Store::from_image([fill(9), fill(9), fill(9), fill(9)].concat()).unwrap()
}

#[test]
fn overlays_round_trip_without_promoting() {
    let source = sample();
    let before = view(&source);
    let bytes = source.encode_overlays();
    assert_eq!(view(&source), before, "encoding changes nothing");
    // Each layer: two counts, one zero sector's index and one entry, plus
    // next_write_seq and two unflushed write_seq stamps.
    assert_eq!(bytes.len(), 8 + 8 + 2 * (16 + 8 + ENTRY) + 8 + 2 * 8);
    let mut restored = base();
    restored.replace_overlays(&bytes).unwrap();
    assert_eq!(view(&restored), before);
    assert_eq!(before, (vec![3, 9, 0, 0], vec![1, 9, 0, 9]));
    assert_eq!(restored.encode_overlays(), bytes);
    // Replacement discards whatever overlays the destination already had.
    let mut other = sample();
    other.write(1, &fill(7)).unwrap();
    other.flush();
    other.replace_overlays(&base().encode_overlays()).unwrap();
    assert_eq!(view(&other), (vec![9; 4], vec![9; 4]));
}

#[test]
fn every_malformed_encoding_is_rejected_without_change() {
    let valid = sample().encode_overlays();
    let entry = |sector: u64| [sector.to_le_bytes().to_vec(), fill(5)].concat();
    let layer = |sectors: &[u64]| {
        let mut bytes = (sectors.len() as u64).to_le_bytes().to_vec();
        bytes.extend(0u64.to_le_bytes());
        for &sector in sectors {
            bytes.extend(entry(sector));
        }
        bytes
    };
    let encode = |capacity: u64, durable: Vec<u8>, unflushed: Vec<u8>| {
        let mut out = [
            MAGIC.to_vec(),
            capacity.to_le_bytes().to_vec(),
            durable,
            unflushed,
        ]
        .concat();
        out.extend_from_slice(&0u64.to_le_bytes());
        out
    };
    let mut cases = vec![
        (
            b"SBXSTOR1"
                .iter()
                .copied()
                .chain(valid[8..].iter().copied())
                .collect(),
            CodecError::Magic,
        ),
        (encode(5, layer(&[]), layer(&[])), CodecError::Capacity),
        ([valid.clone(), vec![0]].concat(), CodecError::Trailing),
        (encode(4, layer(&[1, 1]), layer(&[])), CodecError::Order),
        (encode(4, layer(&[]), layer(&[2, 1])), CodecError::Order),
        (encode(4, layer(&[4]), layer(&[])), CodecError::Range),
        (encode(4, layer(&[u64::MAX]), layer(&[])), CodecError::Range),
        (
            encode(4, layer(&[0, 1, 2, 3, 3]), layer(&[])),
            CodecError::Count,
        ),
    ];
    // Counts larger than the remaining input fail before allocation.
    for count in [2, u64::MAX] {
        let mut bytes = encode(4, layer(&[0]), layer(&[]));
        bytes[16..24].copy_from_slice(&count.to_le_bytes());
        cases.push((bytes, CodecError::Count));
    }
    // Every strict prefix of a valid encoding is incomplete.
    for length in 0..valid.len() {
        cases.push((valid[..length].to_vec(), CodecError::Truncated));
    }
    for (bytes, expected) in cases {
        let mut store = sample();
        let before = (view(&store), store.encode_overlays());
        let error = store.replace_overlays(&bytes).unwrap_err();
        // A truncated layer may surface first as a count exceeding the input.
        if expected == CodecError::Truncated {
            assert!(
                matches!(error, CodecError::Truncated | CodecError::Count),
                "{error:?}"
            );
        } else {
            assert_eq!(error, expected);
        }
        assert_eq!((view(&store), store.encode_overlays()), before);
    }
}

#[test]
fn layers_may_share_sectors_and_empty_overlays_are_minimal() {
    let mut store = Store::zeroed(2).unwrap();
    assert_eq!(store.encode_overlays().len(), 56);
    store.write(1, &fill(4)).unwrap();
    store.flush();
    store.write(1, &fill(6)).unwrap();
    let mut restored = Store::zeroed(2).unwrap();
    restored.replace_overlays(&store.encode_overlays()).unwrap();
    assert_eq!(view(&restored), (vec![0, 6], vec![0, 4]));
}

#[test]
fn the_written_encoding_is_the_encoded_one() {
    let source = sample();
    let mut written = Vec::new();
    source.write_overlays(&mut written).unwrap();
    assert_eq!(written, source.encode_overlays());
}

#[test]
fn the_unflushed_layer_alone_decides_the_same_loss() {
    let source = sample();
    let bytes = source.encode_overlays();
    let unflushed = base()
        .unflushed_layer(&mut std::io::Cursor::new(&bytes))
        .unwrap();
    // Sample's unflushed writes are sectors 0 and 3; its durable ones are not here.
    assert_eq!(unflushed.overlay_sectors(), 2);
    for torn in [None, Some((7, "store"))] {
        let (next, lost, survivors) = source.crash_survivors(torn, 3).unwrap();
        let (_, alone_lost, alone_survivors) = unflushed.crash_survivors(torn, 3).unwrap();
        assert_eq!((lost, &survivors), (alone_lost, &alone_survivors));
        // The survivors select that loss again, in place, on a decoded copy.
        let mut again = base();
        again.replace_overlays(&bytes).unwrap();
        let again_lost = again.crash_keeping(|sector, _| survivors.binary_search(&sector).is_ok());
        assert_eq!(again_lost, lost);
        assert_eq!(view(&again), view(&next));
        assert!(again.encode_overlays() == next.encode_overlays());
    }
    // A wrong capacity, a truncated layer and trailing bytes are refused.
    let other = Store::zeroed(9).unwrap();
    assert!(other.unflushed_layer(&mut std::io::Cursor::new(&bytes)).is_err());
    assert!(base()
        .unflushed_layer(&mut std::io::Cursor::new(&bytes[..bytes.len() - 1]))
        .is_err());
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(base()
        .unflushed_layer(&mut std::io::Cursor::new(&trailing))
        .is_err());
}

/// One layer of a hand-built encoding: how many sectors it claims,
/// its zero sectors and its data sectors (each filled with one byte).
type CompactLayer<'a> = (u64, &'a [u64], &'a [(u64, u8)]);

/// A hand-built encoding of two such layers (with optional write_seq tail).
fn compact(capacity: u64, layers: [CompactLayer<'_>; 2]) -> Vec<u8> {
    compact_with_seqs(capacity, layers, 0, &[])
}

fn compact_with_seqs(
    capacity: u64,
    layers: [CompactLayer<'_>; 2],
    next_write_seq: u64,
    unflushed_seqs: &[u64],
) -> Vec<u8> {
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&capacity.to_le_bytes());
    for (count, zeros, data) in layers {
        bytes.extend_from_slice(&count.to_le_bytes());
        bytes.extend_from_slice(&(zeros.len() as u64).to_le_bytes());
        for sector in zeros {
            bytes.extend_from_slice(&sector.to_le_bytes());
        }
        for (sector, value) in data {
            bytes.extend_from_slice(&sector.to_le_bytes());
            bytes.extend_from_slice(&fill(*value));
        }
    }
    bytes.extend_from_slice(&next_write_seq.to_le_bytes());
    for seq in unflushed_seqs {
        bytes.extend_from_slice(&seq.to_le_bytes());
    }
    bytes
}

#[test]
fn zero_sectors_are_their_indices_alone() {
    // Sample's zero writes are sector 2 (durable) and sector 3 (unflushed).
    // Sample's unflushed writes after flush: sector 0 (seq 1), sector 3 (seq 2).
    let source = sample();
    let mut bytes = Vec::new();
    source.write_overlays(&mut bytes).unwrap();
    assert_eq!(
        bytes,
        compact_with_seqs(
            4,
            [(2, &[2], &[(0, 1)]), (2, &[3], &[(0, 3)])],
            2,
            &[1, 2],
        )
    );
    validate_overlays(&bytes, 4).unwrap();
    let mut restored = base();
    restored.replace_overlays(&bytes).unwrap();
    assert_eq!(view(&restored), view(&source));
    assert!(restored.encode_overlays() == source.encode_overlays());
    // A zero sector that is not the shared allocation encodes the same.
    let mut copy = base();
    copy.replace_overlays(&bytes).unwrap();
    copy.durable.insert(2, std::sync::Arc::new([0; SECTOR]));
    assert_eq!(copy.encode_overlays(), bytes);
}

#[test]
fn zero_and_data_sectors_interleave_in_sector_order() {
    let bytes = compact(8, [(5, &[1, 4, 7], &[(0, 6), (5, 8)]), (0, &[], &[])]);
    let mut store = Store::zeroed(8).unwrap();
    store.replace_overlays(&bytes).unwrap();
    let first: Vec<u8> = (0..8).map(|s| store.sector(s)[0]).collect();
    assert_eq!(first, [6, 0, 0, 0, 0, 8, 0, 0]);
    assert_eq!(store.overlay_sectors(), 5);
    let mut again = Vec::new();
    store.write_overlays(&mut again).unwrap();
    assert_eq!(again, bytes);
}

#[test]
fn invalid_zero_sector_lists_are_refused_whole() {
    let empty: CompactLayer<'_> = (0, &[], &[]);
    let cases: [(Vec<u8>, CodecError); 8] = [
        // A zero sector out of range, out of order, and repeated.
        (compact(4, [(1, &[4], &[]), empty]), CodecError::Range),
        (compact(4, [(2, &[2, 1], &[]), empty]), CodecError::Order),
        (compact(4, [(2, &[1, 1], &[]), empty]), CodecError::Order),
        // A sector that is both a zero sector and a data sector.
        (compact(4, [(2, &[1], &[(1, 5)]), empty]), CodecError::Order),
        // Data sectors out of order.
        (compact(4, [(2, &[], &[(2, 5), (1, 5)]), empty]), CodecError::Order),
        // More zero sectors than sectors, and more sectors than the input holds.
        (compact(4, [(1, &[1, 2], &[]), empty]), CodecError::Count),
        (compact(4, [(3, &[1], &[(2, 5)]), empty]), CodecError::Count),
        // More sectors than the capacity.
        (compact(1, [(2, &[0], &[(0, 5)]), empty]), CodecError::Count),
    ];
    for (bytes, error) in cases {
        let capacity = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let mut store = Store::zeroed(capacity).unwrap();
        store.write(0, &fill(9)).unwrap();
        let before = store.encode_overlays();
        assert_eq!(store.replace_overlays(&bytes), Err(error));
        assert_eq!(validate_overlays(&bytes, capacity), Err(error));
        assert!(store.encode_overlays() == before);
    }
    let mut trailing = compact(4, [(1, &[1], &[]), empty]);
    trailing.push(0);
    assert_eq!(validate_overlays(&trailing, 4), Err(CodecError::Trailing));
    assert_eq!(
        validate_overlays(&compact(4, [(1, &[1], &[]), empty]), 5),
        Err(CodecError::Capacity)
    );
}
