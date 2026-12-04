//! A snapshot's PV page and RAM between the worker and its client: the page,
//! then each RAM segment in layout order, in [run form]. Only stored units
//! cross; a zero unit costs nothing to write and nothing to read back except
//! where the restoring boot wrote it first.
//!
//! [run form]: seedbox_machine::snapshot::pages
use super::{boot, memory::GRANULE, Result, PAGE_BYTES};
use seedbox_machine::snapshot::pages::{Kind, Runs, Scanner, UNIT};
use std::io::{self, Read, Write};

/// Each RAM segment's offset in the mapping and length, in layout order.
fn segments(layout: &boot::RamLayout) -> Result<Vec<(usize, usize)>> {
    layout
        .segments
        .iter()
        .map(|region| {
            let count = (region.end - region.start) as usize;
            Ok((layout.offset(region.start, count)?, count))
        })
        .collect()
}

/// Units in an image of `capacity` bytes of RAM.
pub(super) fn units(capacity: u64) -> u64 {
    (PAGE_BYTES as u64 + capacity) / UNIT as u64
}

/// A stored span: in the PV page (`None`) or a segment, and where.
type Span = (Option<usize>, std::ops::Range<usize>);

/// Write the PV page and RAM in run form. `ram` passes the mapping's bytes
/// from an offset for a length to its callback, in order and in whole units.
/// It is called once per segment to classify the units, then once per span
/// of stored units (many times, or not at all) to write them.
pub(super) fn write(
    out: &mut impl Write,
    page: &[u8],
    layout: &boot::RamLayout,
    mut ram: impl FnMut(usize, usize, &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()>,
) -> Result<()> {
    let segments = segments(layout)?;
    let mut scanner = Scanner::new();
    let mut spans: Vec<Span> = Vec::new();
    let mut record = |piece: Option<usize>, range: std::ops::Range<usize>| match spans.last_mut() {
        Some((last, previous)) if *last == piece && previous.end == range.start => {
            previous.end = range.end;
        }
        _ => spans.push((piece, range)),
    };
    scanner
        .push(page, |range| {
            record(None, range);
            Ok(())
        })
        .map_err(|e| format!("PV snapshot page: {e}"))?;
    for (index, &(offset, count)) in segments.iter().enumerate() {
        let mut at = 0;
        ram(offset, count, &mut |chunk| {
            let base = at;
            at += chunk.len();
            scanner.push(chunk, |range| {
                record(Some(index), base + range.start..base + range.end);
                Ok(())
            })
        })
        .map_err(|e| format!("PV snapshot RAM: {e}"))?;
    }
    let write = || -> io::Result<()> {
        scanner.finish().write(out)?;
        for (piece, range) in &spans {
            match piece {
                None => out.write_all(&page[range.clone()])?,
                Some(index) => {
                    let offset = segments[*index].0 + range.start;
                    ram(offset, range.len(), &mut |chunk| out.write_all(chunk))?;
                }
            }
        }
        Ok(())
    };
    write().map_err(|e| format!("PV snapshot RAM: {e}"))
}

/// Restore the PV page and RAM from run form: the runs, already read and
/// checked against the image, then the stored units from `stored`. RAM
/// holds what the restoring boot loaded, in the granules `populated` marks,
/// and zero elsewhere; a zero unit is written only where the boot wrote, so
/// no boot byte survives where the capture had zero.
pub(super) fn restore(
    runs: &Runs,
    stored: &mut impl Read,
    page: &mut [u8],
    ram: &mut [u8],
    layout: &boot::RamLayout,
    populated: &[bool],
) -> Result<()> {
    let mut pieces = vec![(None, 0usize, page.len())];
    pieces.extend(
        segments(layout)?
            .into_iter()
            .map(|(offset, count)| (Some(()), offset, count)),
    );
    let mut piece = 0;
    let mut within = 0usize;
    let mut last = [0u8; UNIT];
    for (kind, count) in runs.iter() {
        let mut left = count as usize * UNIT;
        while left > 0 {
            let (target, offset, length) = pieces
                .get(piece)
                .copied()
                .ok_or("PV snapshot page runs exceed the image")?;
            let take = left.min(length - within);
            let bytes = match target {
                None => &mut page[within..within + take],
                Some(()) => &mut ram[offset + within..offset + within + take],
            };
            match kind {
                Kind::Stored => {
                    stored
                        .read_exact(bytes)
                        .map_err(|e| format!("PV snapshot RAM read: {e}"))?;
                    last.copy_from_slice(&bytes[take - UNIT..]);
                }
                Kind::Repeat => {
                    for unit in bytes.as_chunks_mut::<UNIT>().0 {
                        *unit = last;
                    }
                }
                Kind::Zero => match target {
                    None => bytes.fill(0),
                    Some(()) => {
                        for (index, unit) in bytes.as_chunks_mut::<UNIT>().0.iter_mut().enumerate()
                        {
                            let at = offset + within + index * UNIT;
                            if populated.get(at / GRANULE).copied().unwrap_or(false) {
                                unit.fill(0);
                            }
                        }
                    }
                },
            }
            left -= take;
            within += take;
            if within == length {
                piece += 1;
                within = 0;
            }
        }
    }
    if piece != pieces.len() || within != 0 {
        return Err("PV snapshot page runs do not cover the image".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
