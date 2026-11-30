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
    let layout = boot::RamLayout::native(8 << 20).unwrap();
    let short = boot::RamLayout::native(4 << 20).unwrap();
    let (page, ram) = image(&short);
    let form = written(&page, &ram, &short, usize::MAX);
    let (runs, stored) = Runs::split(&form).unwrap();
    let mut target = vec![0u8; layout.span];
    let populated = vec![false; target.len() / GRANULE];
    assert!(restore(
        &runs,
        &mut &stored[..],
        &mut page.clone(),
        &mut target,
        &layout,
        &populated
    )
    .is_err());
}
