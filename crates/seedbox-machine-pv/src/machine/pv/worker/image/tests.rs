use super::*;

/// A page and RAM with zero, repeated and distinct units.
fn image(layout: &boot::RamLayout) -> (Vec<u8>, Vec<u8>) {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut fill = |bytes: &mut [u8]| {
        for (index, unit) in bytes.chunks_mut(UNIT).enumerate() {
            match index % 6 {
                0 | 1 => {}
                2 | 3 => unit.fill(0x3c),
                _ => {
                    for byte in unit {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        *byte = state as u8;
                    }
                }
            }
        }
    };
    let mut page = vec![0u8; PAGE_BYTES];
    fill(&mut page);
    let mut ram = vec![0u8; layout.span];
    for &(offset, count) in &segments(layout).unwrap() {
        fill(&mut ram[offset..offset + count]);
    }
    (page, ram)
}

/// The file `write` makes, with `ram` handing out `piece` bytes at a time.
fn written(page: &[u8], ram: &[u8], layout: &boot::RamLayout, piece: usize) -> Vec<u8> {
    let mut out = vec![];
    write(&mut out, page, layout, |offset, count, each| {
        for chunk in ram[offset..offset + count].chunks(piece) {
            each(chunk)?;
        }
        Ok(())
    })
    .unwrap();
    out
}

#[test]
fn run_form_does_not_depend_on_how_ram_is_handed_out() {
    let layout = boot::RamLayout::native(8 << 20).unwrap();
    let (page, ram) = image(&layout);
    let whole = written(&page, &ram, &layout, usize::MAX);
    for piece in [GRANULE, 3 * UNIT, UNIT] {
        assert_eq!(written(&page, &ram, &layout, piece), whole, "{piece}");
    }
    let (runs, stored) = Runs::split(&whole).unwrap();
    assert_eq!(runs.units(), units(layout.capacity));
    assert!(
        stored.len() < ram.len() / 2,
        "zero and repeated units are not written"
    );
}

#[test]
fn restore_reproduces_the_image_and_zeroes_what_the_boot_loaded() {
    let layout = boot::RamLayout::native(8 << 20).unwrap();
    let (page, ram) = image(&layout);
    let form = written(&page, &ram, &layout, GRANULE);
    let (runs, stored) = Runs::split(&form).unwrap();
    // The restoring boot loaded bytes into some granules; elsewhere RAM is
    // still zero. A granule the boot wrote holds units the capture has zero.
    let mut populated = vec![false; ram.len() / GRANULE];
    let mut target_page = vec![0x77u8; PAGE_BYTES];
    let mut target = vec![0u8; ram.len()];
    let last = populated.len() - 1;
    for granule in [0, 1, 5, last] {
        populated[granule] = true;
        target[granule * GRANULE..(granule + 1) * GRANULE].fill(0xee);
    }
    restore(
        &runs,
        &mut &stored[..],
        &mut target_page,
        &mut target,
        &layout,
        &populated,
    )
    .unwrap();
    assert_eq!(target_page, page);
    assert_eq!(target, ram);
    // Restored, the image writes the same run form again.
    assert_eq!(written(&target_page, &target, &layout, usize::MAX), form);
}

#[test]
fn restore_refuses_runs_that_do_not_cover_the_image() {
    let large = boot::RamLayout::native(8 << 20).unwrap();
    let small = boot::RamLayout::native(4 << 20).unwrap();
    for (from, into, expected) in [
        (&small, &large, "do not cover the image"),
        (&large, &small, "exceed the image"),
    ] {
        let (page, ram) = image(from);
        let form = written(&page, &ram, from, usize::MAX);
        let (runs, stored) = Runs::split(&form).unwrap();
        let mut target = vec![0u8; into.span];
        let populated = vec![false; target.len() / GRANULE];
        let error = restore(
            &runs,
            &mut &stored[..],
            &mut page.clone(),
            &mut target,
            into,
            &populated,
        )
        .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

/// Two segments around a hole, as an x86-64 MMIO hole lays out a large
/// machine, at a size a test can hold.
fn split_layout() -> boot::RamLayout {
    let base = 0x4000_0000;
    boot::RamLayout {
        capacity: 7 << 20,
        base,
        span: 8 << 20,
        segments: vec![base..base + (3 << 20), base + (4 << 20)..base + (8 << 20)],
    }
}

#[test]
fn restore_writes_only_stored_repeated_and_boot_loaded_units_across_a_hole() {
    let layout = split_layout();
    let (page, mut ram) = image(&layout);
    let [(first, length), (second, _)] = segments(&layout).unwrap()[..] else {
        panic!("two segments");
    };
    // A stored unit, then repeats that run on across the hole.
    let end = first + length;
    ram[end - 3 * UNIT..end].fill(0x3c);
    ram[second..second + 3 * UNIT].fill(0x3c);
    let form = written(&page, &ram, &layout, GRANULE);
    let (runs, stored) = Runs::split(&form).unwrap();
    assert!(runs
        .iter()
        .any(|(kind, count)| kind == Kind::Repeat && count >= 6));
    // The boot loaded a granule of the second segment that holds zero units
    // of the capture; everywhere else RAM is still zero.
    let zero = |index: usize| second + index * UNIT;
    let loaded = zero(12) / GRANULE;
    let mut populated = vec![false; ram.len() / GRANULE];
    populated[loaded] = true;
    let mut target = vec![0u8; ram.len()];
    target[loaded * GRANULE..(loaded + 1) * GRANULE].fill(0xee);
    // Sentinels where restore must not write: the hole, and a zero unit of
    // the capture in a granule the boot did not load.
    let hole = first + length + UNIT;
    let untouched = (13..)
        .step_by(6)
        .map(zero)
        .find(|at| at / GRANULE != loaded)
        .unwrap();
    assert!(ram[untouched..untouched + UNIT].iter().all(|&b| b == 0));
    target[hole] = 0x99;
    target[untouched] = 0x99;
    let mut target_page = vec![0x77u8; PAGE_BYTES];
    restore(
        &runs,
        &mut &stored[..],
        &mut target_page,
        &mut target,
        &layout,
        &populated,
    )
    .unwrap();
    assert_eq!(target[hole], 0x99, "the hole was written");
    assert_eq!(
        target[untouched], 0x99,
        "an untouched zero unit was written"
    );
    target[hole] = 0;
    target[untouched] = 0;
    assert_eq!(target_page, page);
    assert_eq!(target, ram);
}
