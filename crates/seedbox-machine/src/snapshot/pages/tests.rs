use super::*;

/// A run list of at most `limit` bytes, read as a body reads it.
fn read_runs(input: &mut &[u8], limit: u64, units: u64) -> Result<Runs> {
    let count = Runs::count(input, limit, units)?;
    Runs::read(input, count, units)
}

fn units(kinds: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; kinds.len() * UNIT];
    for (unit, &fill) in bytes.chunks_mut(UNIT).zip(kinds) {
        unit.fill(fill);
        if fill != 0 {
            unit[17] = fill.wrapping_add(1);
        }
    }
    bytes
}

/// Scan `bytes` as two pushes split at `split` units, then expand.
fn round_trip(bytes: &[u8], split: usize) -> Runs {
    let mut stored = vec![];
    let mut scanner = Scanner::new();
    let (first, second) = bytes.split_at(split * UNIT);
    for part in [first, second] {
        scanner
            .push(part, |span| {
                stored.extend_from_slice(&part[span]);
                Ok(())
            })
            .unwrap();
    }
    let runs = scanner.finish();
    assert_eq!(stored.len() as u64, runs.stored() * UNIT as u64);
    let mut list = vec![];
    runs.write(&mut list).unwrap();
    assert_eq!(list.len() as u64, runs.encoded_len());
    let read = read_runs(&mut &list[..], list.len() as u64, runs.units()).unwrap();
    assert_eq!(read, runs);
    let mut out = vec![0u8; bytes.len()];
    read.expand(&mut &stored[..], &mut out).unwrap();
    assert_eq!(out, bytes);
    runs
}

#[test]
fn zero_repeat_and_mixed_images_round_trip_exactly() {
    let zero = round_trip(&units(&[0; 16]), 7);
    assert_eq!(zero.iter().collect::<Vec<_>>(), [(Kind::Zero, 16)]);
    let repeat = round_trip(&units(&[9; 16]), 3);
    assert_eq!(
        repeat.iter().collect::<Vec<_>>(),
        [(Kind::Stored, 1), (Kind::Repeat, 15)]
    );
    // A repeat is of the last stored unit, across pushes and zero runs.
    let mixed = round_trip(&units(&[0, 4, 4, 5, 0, 0, 5, 5, 6, 7, 7, 0]), 5);
    assert_eq!(
        mixed.iter().collect::<Vec<_>>(),
        [
            (Kind::Zero, 1),
            (Kind::Stored, 1),
            (Kind::Repeat, 1),
            (Kind::Stored, 1),
            (Kind::Zero, 2),
            (Kind::Repeat, 2),
            (Kind::Stored, 2),
            (Kind::Repeat, 1),
            (Kind::Zero, 1),
        ]
    );
    assert_eq!(mixed.stored(), 4);
    round_trip(&[], 0);
}

fn list(runs: &[(u8, u32)]) -> Vec<u8> {
    let mut out = (runs.len() as u64).to_le_bytes().to_vec();
    for &(kind, count) in runs {
        out.push(kind);
        out.extend_from_slice(&count.to_le_bytes());
    }
    let digest = Sha256::digest(&out);
    out.extend_from_slice(&digest);
    out
}

#[test]
fn a_changed_run_fails_the_list_digest() {
    // [stored, zero, stored] read as [stored, repeat, stored] would restore
    // the first unit in the second's place.
    let good = list(&[(STORED, 1), (ZERO, 1), (STORED, 1)]);
    read_runs(&mut &good[..], good.len() as u64, 3).unwrap();
    let mut flipped = good.clone();
    assert_eq!(flipped[8 + 5], ZERO);
    flipped[8 + 5] = REPEAT;
    assert!(matches!(
        read_runs(&mut &flipped[..], flipped.len() as u64, 3),
        Err(CodecError::Invalid("page run list digest"))
    ));
    let mut digest = good.clone();
    *digest.last_mut().unwrap() ^= 1;
    assert!(matches!(
        read_runs(&mut &digest[..], digest.len() as u64, 3),
        Err(CodecError::Invalid("page run list digest"))
    ));
}

#[test]
fn run_lists_that_do_not_cover_the_body_or_break_the_rules_are_refused() {
    let read = |runs: &[(u8, u32)], units: u64| {
        let bytes = list(runs);
        read_runs(&mut &bytes[..], bytes.len() as u64, units)
    };
    read(&[(STORED, 1), (REPEAT, 2), (ZERO, 1)], 4).unwrap();
    for (runs, units, expected) in [
        (&[(STORED, 2)][..], 3, "page runs do not cover the body"),
        (&[(STORED, 2), (ZERO, 2)], 3, "page runs exceed the body"),
        (&[(REPEAT, 1)], 1, "page run"),
        (&[(ZERO, 0), (STORED, 1)], 2, "page run"),
        (&[(STORED, 1), (STORED, 1)], 2, "page run"),
        (&[(3, 1)], 1, "page run kind"),
        (&[(ZERO, 1), (STORED, 1)], 1, "page run count"),
    ] {
        assert!(
            matches!(read(runs, units), Err(CodecError::Invalid(found)) if found == expected),
            "{runs:?}"
        );
    }
    // A count the encoded bytes or the units cannot hold is refused before
    // any run is read.
    let mut huge = list(&[(STORED, 1)]);
    huge[..8].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(matches!(
        read_runs(&mut &huge[..], huge.len() as u64, 1),
        Err(CodecError::Invalid("page run count"))
    ));
    let two = list(&[(STORED, 1), (ZERO, 1)]);
    assert!(matches!(
        read_runs(&mut &two[..], two.len() as u64, 1),
        Err(CodecError::Invalid("page run count"))
    ));
}

#[test]
fn partial_units_are_refused() {
    let mut scanner = Scanner::new();
    assert!(scanner.push(&[1; UNIT + 1], |_| Ok(())).is_err());
    let runs = read_runs(&mut &list(&[(ZERO, 1)])[..], 45, 1).unwrap();
    assert!(runs.expand(&mut &[][..], &mut [0; UNIT + 1]).is_err());
}

#[test]
fn a_truncated_run_list_is_invalid_and_other_read_errors_stay_io() {
    let whole = list(&[(STORED, 1), (ZERO, 1)]);
    // Cut inside the count, at a run boundary, inside a run and inside the
    // digest.
    for cut in [3, 8, 13, 15, 20] {
        assert!(
            matches!(
                read_runs(&mut &whole[..cut], whole.len() as u64, 2),
                Err(CodecError::Invalid("truncated page run list"))
            ),
            "cut at {cut}"
        );
    }
    struct Failing;
    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("disk"))
        }
    }
    assert!(matches!(
        Runs::count(&mut Failing, whole.len() as u64, 2),
        Err(CodecError::Io(_))
    ));
    assert!(matches!(
        Runs::read(&mut Failing, 1, 2),
        Err(CodecError::Io(_))
    ));
}
