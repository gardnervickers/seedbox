use super::*;
use crate::snapshot::DecodeLimits;
use crate::test_support::pages::run_form as form;
use sha2::{Digest, Sha256};

fn limits() -> DecodeLimits {
    DecodeLimits {
        encoded_bytes: 1 << 30,
        allocation_bytes: 1 << 30,
        // A page body claims an item per unit it could hold a run for.
        collection_items: 1 << 16,
        total_items: 1 << 16,
        string_bytes: 1000,
        blob_bytes: 64 << 20,
    }
}

/// A fixed input with near and far repeats: pseudo-random 4 KiB pages, some
/// of them repeated 1 MiB later, and zero runs.
fn fixture() -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut bytes = vec![0u8; 4 << 20];
    for (index, page) in bytes.chunks_mut(4096).enumerate() {
        match index % 5 {
            0 | 1 => {
                for byte in page {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *byte = state as u8 & 0x3f;
                }
            }
            2 => page.fill(0x5a),
            _ => {}
        }
    }
    let (first, rest) = bytes.split_at_mut(1 << 20);
    rest[..1 << 20].copy_from_slice(first);
    bytes
}

/// Descriptors, then bodies, as a codec writes them.
fn wire(bodies: &[&Encoded]) -> Vec<u8> {
    let mut out = vec![];
    let mut w = Writer::new(&mut out);
    for body in bodies {
        body.describe(&mut w).unwrap();
    }
    for body in bodies {
        body.write(&mut w).unwrap();
    }
    out
}

fn decode<const N: usize>(bytes: &[u8], limits: &DecodeLimits) -> Result<[Vec<u8>; N]> {
    let mut input = bytes;
    let mut r = Reader::new(&mut input, bytes.len() as u64, 0, limits)?;
    let descriptors = r.descriptors::<N>()?;
    let mut out = [(); N].map(|_| Vec::new());
    for (descriptor, out) in descriptors.iter().zip(&mut out) {
        out.resize(descriptor.decoded(), 0);
        r.body(descriptor, out)?;
    }
    r.finish()?;
    Ok(out)
}

fn digest(encoded: &Encoded) -> String {
    let mut out = vec![];
    encoded.write(&mut Writer::new(&mut out)).unwrap();
    hex::encode(Sha256::digest(&out))
}

#[test]
fn bodies_round_trip_exactly() {
    let bytes = fixture();
    let long = Encoded::new(&bytes, Frame::Long).unwrap();
    let plain = Encoded::new(&bytes, Frame::Plain).unwrap();
    let pages = Encoded::new(&form(&bytes), Frame::Pages).unwrap();
    let empty = Encoded::new(&[], Frame::Long).unwrap();
    assert!(empty.is_empty());
    assert!(
        long.len() < plain.len(),
        "long matching finds the far repeat"
    );
    let [a, b, c, d] = decode::<4>(&wire(&[&long, &empty, &plain, &pages]), &limits()).unwrap();
    assert_eq!(a, bytes);
    assert!(b.is_empty());
    assert_eq!(c, bytes);
    assert_eq!(d, bytes);
    for image in [vec![0u8; 64 * UNIT], vec![0x6bu8; 64 * UNIT]] {
        let pages = Encoded::new(&form(&image), Frame::Pages).unwrap();
        assert!(pages.len() < 200, "{}", pages.len());
        assert_eq!(decode::<1>(&wire(&[&pages]), &limits()).unwrap()[0], image);
    }
}

#[test]
fn one_snapshot_encodes_to_the_same_bytes_every_time() {
    let bytes = fixture();
    let pages = form(&bytes);
    let small = form(&bytes[..UNIT]);
    for (bytes, frame) in [
        (&bytes, Frame::Long),
        (&bytes, Frame::Plain),
        (&pages, Frame::Pages),
    ] {
        let first = Encoded::new(bytes, frame).unwrap();
        let again = Encoded::new(bytes, frame).unwrap();
        let [threaded, _] =
            Encoded::all([(&bytes[..], frame), (&small[..], Frame::Pages)]).unwrap();
        assert_eq!(first.bytes, again.bytes);
        assert_eq!(first.bytes, threaded.bytes);
    }
}

/// A zstd upgrade or a changed parameter changes these digests, and with them
/// every new capture's: review it rather than finding it in a campaign.
#[test]
fn a_fixed_input_encodes_to_its_checked_in_digest() {
    let bytes = fixture();
    assert_eq!(
        digest(&Encoded::new(&bytes, Frame::Long).unwrap()),
        "ddb06bc55a50af31fca9d6d9e25b7a164c0c64ea8cb9133c2c9ff9f8d0ea2438"
    );
    assert_eq!(
        digest(&Encoded::new(&bytes, Frame::Plain).unwrap()),
        "05d7697f0c08c5be4db9ab519f9e541552aeaa9c6a0686e8c61d00e4fc65c718"
    );
    assert_eq!(
        digest(&Encoded::new(&form(&bytes), Frame::Pages).unwrap()),
        "7b74fc26fc9d5f072e36d13e6ae3fe0dd77b2e1ddc5ba05ecbb24e29ed572281"
    );
}

/// A reader that fails the test if any body byte is read.
struct Descriptors<'a> {
    bytes: &'a [u8],
    descriptors: usize,
}
impl Read for Descriptors<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        assert!(self.descriptors > 0, "a body byte was read");
        let count = out.len().min(self.descriptors).min(self.bytes.len());
        out[..count].copy_from_slice(&self.bytes[..count]);
        self.bytes = &self.bytes[count..];
        self.descriptors -= count;
        Ok(count)
    }
}

#[test]
fn oversized_decoded_lengths_are_refused_before_any_body_is_read() {
    let bytes = vec![7u8; 1 << 20];
    let body = Encoded::new(&bytes, Frame::Plain).unwrap();
    let wire = wire(&[&body]);
    for (blob, allocation, expected) in [
        ((1 << 20) - 1, 1 << 30, "blob bytes"),
        (1 << 20, 1 << 20, "allocation bytes"),
    ] {
        let limits = DecodeLimits {
            blob_bytes: blob,
            allocation_bytes: allocation,
            ..limits()
        };
        let mut input = Descriptors {
            bytes: &wire,
            descriptors: 17,
        };
        let mut r = Reader::new(&mut input, wire.len() as u64, 0, &limits).unwrap();
        assert!(matches!(
            r.descriptors::<1>(),
            Err(CodecError::Limit(found)) if found == expected
        ));
    }
}

#[test]
fn a_page_body_is_charged_its_runs_as_items_and_its_window_within_its_length() {
    // One stored unit: one run, in a frame that declares no content size, so
    // zstd allocates its whole window to decode it.
    let pages = Encoded::new(&form(&[0x6b; UNIT]), Frame::Pages).unwrap();
    let one = wire(&[&pages]);
    let needed = 2 * UNIT as u64 + DECODER_SCRATCH + std::mem::size_of::<(u8, u32)>() as u64;
    let enough = DecodeLimits {
        allocation_bytes: needed,
        ..limits()
    };
    assert_eq!(decode::<1>(&one, &enough).unwrap()[0], [0x6b; UNIT]);
    for (limits, expected) in [
        (
            DecodeLimits {
                allocation_bytes: needed - 1,
                ..limits()
            },
            "allocation bytes",
        ),
        (
            DecodeLimits {
                collection_items: 0,
                ..limits()
            },
            "collection items",
        ),
        (
            DecodeLimits {
                total_items: 0,
                ..limits()
            },
            "aggregate items",
        ),
    ] {
        assert!(matches!(
            decode::<1>(&one, &limits),
            Err(CodecError::Limit(found)) if found == expected
        ));
    }
    // Two different stored units are one run, one item, whatever their
    // encoded length.
    let mut two = vec![0x6b; 2 * UNIT];
    two[UNIT] = 0x6c;
    let pages_two = Encoded::new(&form(&two), Frame::Pages).unwrap();
    let one_item = DecodeLimits {
        collection_items: 1,
        total_items: 1,
        ..limits()
    };
    assert_eq!(
        decode::<1>(&wire(&[&pages_two]), &one_item).unwrap()[0],
        two
    );
    // The same unit framed with a window wider than the body: zstd would
    // allocate more than the charge, so the decoder refuses it.
    let mut frame = encoder(Frame::Pages, WINDOW_LOG_MAX, None, UNIT, 0).unwrap();
    frame.write_all(&[0x6b; UNIT]).unwrap();
    let mut wide = form(&[0x6b; UNIT]);
    wide.truncate(wide.len() - UNIT);
    wide.extend(frame.finish().unwrap());
    let wide = Encoded {
        bytes: wide,
        ..pages.clone()
    };
    assert!(matches!(
        decode::<1>(&wire(&[&wide]), &limits()),
        Err(CodecError::Invalid("compressed body"))
    ));
}

#[test]
fn frames_that_declare_more_or_less_than_their_descriptor_are_refused() {
    let bytes = fixture();
    let body = Encoded::new(&bytes, Frame::Long).unwrap();
    for decoded in [bytes.len() + 4096, bytes.len() - 4096] {
        let lying = Encoded {
            decoded: decoded as u64,
            ..body.clone()
        };
        assert!(matches!(
            decode::<1>(&wire(&[&lying]), &limits()),
            Err(CodecError::Invalid("compressed body without its length"))
        ));
    }
}

#[test]
fn a_body_must_end_where_its_frame_does() {
    let bytes = fixture();
    let body = Encoded::new(&bytes, Frame::Plain).unwrap();
    let frame = body.bytes.clone();
    let mut trailing = frame.clone();
    trailing.push(0);
    let mut truncated = frame.clone();
    truncated.pop();
    for frame in [trailing, truncated] {
        let changed = Encoded {
            bytes: frame,
            ..body.clone()
        };
        assert!(matches!(
            decode::<1>(&wire(&[&changed]), &limits()),
            Err(CodecError::Invalid(_))
        ));
    }
    let mut corrupt = frame;
    let middle = corrupt.len() / 2;
    corrupt[middle] ^= 0xff;
    let corrupt = Encoded {
        bytes: corrupt,
        ..body.clone()
    };
    assert!(matches!(
        decode::<1>(&wire(&[&corrupt]), &limits()),
        Err(CodecError::Invalid(_))
    ));
}

#[test]
fn page_bodies_check_their_runs_and_frame() {
    let bytes = fixture();
    let pages = Encoded::new(&form(&bytes), Frame::Pages).unwrap();
    // Declared one unit longer, the run list no longer covers the body.
    let longer = Encoded {
        decoded: pages.decoded + UNIT as u64,
        ..pages.clone()
    };
    assert!(matches!(
        decode::<1>(&wire(&[&longer]), &limits()),
        Err(CodecError::Invalid("page runs do not cover the body"))
    ));
    let partial = Encoded {
        decoded: pages.decoded - 1,
        ..pages.clone()
    };
    assert!(matches!(
        decode::<1>(&wire(&[&partial]), &limits()),
        Err(CodecError::Invalid("page body length"))
    ));
    let mut truncated = pages.clone();
    truncated.bytes.pop();
    assert!(matches!(
        decode::<1>(&wire(&[&truncated]), &limits()),
        Err(CodecError::Invalid(_))
    ));
    // Shorter than a run list with its digest and one run: refused from its
    // descriptor, before any body byte is read.
    let short = Encoded {
        bytes: pages.bytes[..(LIST_BYTES + RUN_BYTES - 1) as usize].to_vec(),
        ..pages.clone()
    };
    let short = wire(&[&short]);
    let mut input = Descriptors {
        bytes: &short,
        descriptors: 17,
    };
    let mut r = Reader::new(&mut input, short.len() as u64, 0, &limits()).unwrap();
    assert!(matches!(
        r.descriptors::<1>(),
        Err(CodecError::Invalid("page run count"))
    ));
}

#[test]
fn page_bodies_decode_to_their_run_form() {
    let bytes = fixture();
    let form = form(&bytes);
    let wire = wire(&[&Encoded::new(&form, Frame::Pages).unwrap()]);
    let mut input = &wire[..];
    let mut r = Reader::new(&mut input, wire.len() as u64, 0, &limits()).unwrap();
    let [descriptor] = r.descriptors::<1>().unwrap();
    assert_eq!(descriptor.decoded(), bytes.len());
    let mut out = vec![];
    r.page_body(&descriptor, |runs| {
        assert_eq!(runs.units() * UNIT as u64, bytes.len() as u64);
        out.resize(
            runs.encoded_len() as usize + runs.stored() as usize * UNIT,
            0,
        );
        Ok(&mut out[..])
    })
    .unwrap();
    r.finish().unwrap();
    assert_eq!(out, form);
    // A run form that is not one is refused before encoding.
    assert!(Encoded::new(&form[..form.len() - 1], Frame::Pages).is_err());
}

/// Decode the one page body in `wire` to its run form under `limits`.
fn page_form(wire: &[u8], limits: &DecodeLimits) -> Result<Vec<u8>> {
    let mut input = wire;
    let mut r = Reader::new(&mut input, wire.len() as u64, 0, limits)?;
    let [descriptor] = r.descriptors::<1>()?;
    let mut out = vec![];
    r.page_body(&descriptor, |runs| {
        out.resize(
            runs.encoded_len() as usize + runs.stored() as usize * UNIT,
            0,
        );
        Ok(&mut out[..])
    })?;
    r.finish()?;
    Ok(out)
}

#[test]
fn a_page_body_in_run_form_is_charged_its_run_list() {
    // One stored unit: its run form is the 45-byte run list (count, one
    // run, digest) and the unit, 45 bytes more than the decoded length.
    let form = form(&[0x6b; UNIT]);
    let wire = wire(&[&Encoded::new(&form, Frame::Pages).unwrap()]);
    let needed = 2 * UNIT as u64
        + DECODER_SCRATCH
        + std::mem::size_of::<(u8, u32)>() as u64
        + (super::super::pages::LIST_BYTES + RUN_BYTES);
    let mut tight = DecodeLimits {
        allocation_bytes: needed - 1,
        ..limits()
    };
    assert!(matches!(
        page_form(&wire, &tight),
        Err(CodecError::Limit("allocation bytes"))
    ));
    tight.allocation_bytes = needed;
    assert_eq!(page_form(&wire, &tight).unwrap(), form);
}

#[test]
fn an_image_of_no_units_is_an_empty_body() {
    let form = form(&[]);
    // A zero run count and its digest.
    assert_eq!(form.len() as u64, super::super::pages::LIST_BYTES);
    assert_eq!(form[..8], 0u64.to_le_bytes());
    let empty = Encoded::new(&form, Frame::Pages).unwrap();
    assert!(empty.is_empty());
    let wire = wire(&[&empty]);
    assert_eq!(page_form(&wire, &limits()).unwrap(), form);
    let [decoded] = decode::<1>(&wire, &limits()).unwrap();
    assert!(decoded.is_empty());
}

#[test]
fn a_frame_that_asks_for_a_larger_window_is_refused() {
    let bytes = fixture();
    // No pledged size, so the frame header keeps the window it was made with.
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.window_log(WINDOW_LOG_MAX + 1).unwrap();
    encoder.long_distance_matching(true).unwrap();
    encoder.write_all(&bytes).unwrap();
    let mut frame = encoder.finish().unwrap();
    // Declare the body's length too (an 8-byte content size after the window
    // descriptor), so only the window refuses it.
    assert_eq!(frame[4], 0x04, "checksum only, no content size");
    frame[4] = 0xC4;
    frame.splice(6..6, (bytes.len() as u64).to_le_bytes());
    assert_eq!(
        zstd::zstd_safe::get_frame_content_size(&frame).ok(),
        Some(Some(bytes.len() as u64))
    );
    let wide = Encoded {
        kind: ZSTD,
        decoded: bytes.len() as u64,
        bytes: frame,
    };
    assert!(matches!(
        decode::<1>(&wire(&[&wide]), &limits()),
        Err(CodecError::Invalid(_) | CodecError::Limit(_))
    ));
}

#[test]
fn a_frame_that_does_not_declare_the_body_length_is_refused() {
    // A small body whose frame keeps a 128 MiB window and declares no
    // content size: zstd would size its window by the header, far beyond
    // the charge for a 4 MiB body.
    let bytes = fixture();
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.window_log(WINDOW_LOG_MAX).unwrap();
    encoder.write_all(&bytes).unwrap();
    let frame = encoder.finish().unwrap();
    assert!(matches!(
        zstd::zstd_safe::get_frame_content_size(&frame),
        Ok(None)
    ));
    let undeclared = Encoded {
        kind: ZSTD,
        decoded: bytes.len() as u64,
        bytes: frame,
    };
    let tight = DecodeLimits {
        allocation_bytes: 2 * bytes.len() as u64 + DECODER_SCRATCH,
        ..limits()
    };
    assert!(matches!(
        decode::<1>(&wire(&[&undeclared]), &tight),
        Err(CodecError::Invalid("compressed body without its length"))
    ));
    // The writer's own frames declare it.
    let body = Encoded::new(&bytes, Frame::Plain).unwrap();
    assert_eq!(decode::<1>(&wire(&[&body]), &tight).unwrap()[0], bytes);
}

#[test]
fn framing_tags_and_reader_errors_are_distinct() {
    let body = Encoded::new(b"seedbox", Frame::Plain).unwrap();
    let good = wire(&[&body]);
    let mut kind = good.clone();
    kind[0] = 9;
    assert!(matches!(
        decode::<1>(&kind, &limits()),
        Err(CodecError::Invalid("body kind"))
    ));
    let mut extra = good.clone();
    extra.push(0);
    assert!(matches!(
        decode::<1>(&extra, &limits()),
        Err(CodecError::Invalid("body framing"))
    ));
    struct Broken<'a>(&'a [u8]);
    impl Read for Broken<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Err(io::Error::other("injected read"));
            }
            let count = out.len().min(self.0.len());
            out[..count].copy_from_slice(&self.0[..count]);
            self.0 = &self.0[count..];
            Ok(count)
        }
    }
    let mut input = Broken(&good[..17]);
    let mut r = Reader::new(&mut input, good.len() as u64, 0, &limits()).unwrap();
    let [descriptor] = r.descriptors::<1>().unwrap();
    let mut out = vec![0; descriptor.decoded()];
    assert!(matches!(
        r.body(&descriptor, &mut out),
        Err(CodecError::Io(_))
    ));
}

#[test]
fn interrupted_reads_are_retried_to_the_end_of_the_frame() {
    let bytes = b"seedbox ".repeat(4096);
    let body = Encoded::new(&bytes, Frame::Plain).unwrap();
    let good = wire(&[&body]);
    /// One byte per read, each after an interruption, so the frame's last
    /// bytes are still unread when its output is full.
    struct Interrupting<'a> {
        bytes: &'a [u8],
        interrupt: bool,
    }
    impl Read for Interrupting<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.interrupt = !self.interrupt;
            if self.interrupt {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let count = out.len().min(self.bytes.len()).min(1);
            out[..count].copy_from_slice(&self.bytes[..count]);
            self.bytes = &self.bytes[count..];
            Ok(count)
        }
    }
    let mut input = Interrupting {
        bytes: &good,
        interrupt: false,
    };
    let mut r = Reader::new(&mut input, good.len() as u64, 0, &limits()).unwrap();
    let [descriptor] = r.descriptors::<1>().unwrap();
    let mut out = vec![0; descriptor.decoded()];
    r.body(&descriptor, &mut out).unwrap();
    r.finish().unwrap();
    assert_eq!(out, bytes);
}

#[test]
fn a_frame_without_a_content_checksum_is_refused() {
    let bytes = fixture();
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
    encoder.include_checksum(false).unwrap();
    encoder
        .set_pledged_src_size(Some(bytes.len() as u64))
        .unwrap();
    encoder.write_all(&bytes).unwrap();
    let unchecked = Encoded {
        kind: ZSTD,
        decoded: bytes.len() as u64,
        bytes: encoder.finish().unwrap(),
    };
    // zstd itself decodes it.
    assert_eq!(zstd::decode_all(&unchecked.bytes[..]).unwrap(), bytes);
    assert!(matches!(
        decode::<1>(&wire(&[&unchecked]), &limits()),
        Err(CodecError::Invalid("compressed body without a checksum"))
    ));
    let mut short = Encoded::new(&bytes, Frame::Plain).unwrap();
    short.bytes.truncate(4);
    assert!(matches!(
        decode::<1>(&wire(&[&short]), &limits()),
        Err(CodecError::Invalid("compressed body"))
    ));
}

#[test]
fn a_body_is_charged_with_its_window_and_decoder_scratch() {
    // The parts `DECODER_SCRATCH` names, with zstd's context as built here.
    let block = 128 << 10;
    let context = zstd::zstd_safe::DCtx::create().sizeof();
    let parts = zstd::zstd_safe::DCtx::in_size() + block + 2 * block + 64 + context;
    assert!(parts as u64 <= DECODER_SCRATCH, "{parts}");
    let bytes = b"seedbox ".repeat(4096);
    let body = Encoded::new(&bytes, Frame::Plain).unwrap();
    let empty = Encoded::new(&[], Frame::Plain).unwrap();
    let wire = wire(&[&body, &empty]);
    let charged = 2 * bytes.len() as u64 + DECODER_SCRATCH;
    let mut tight = DecodeLimits {
        allocation_bytes: charged - 1,
        ..limits()
    };
    assert!(matches!(
        decode::<2>(&wire, &tight),
        Err(CodecError::Limit("allocation bytes"))
    ));
    tight.allocation_bytes = charged;
    assert_eq!(decode::<2>(&wire, &tight).unwrap()[0], bytes);
}
