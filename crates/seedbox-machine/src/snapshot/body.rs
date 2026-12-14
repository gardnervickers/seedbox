//! Compressed snapshot bodies, shared by the backend codecs.
//!
//! After its metadata a snapshot lists one descriptor per body, then the
//! encoded bodies in the same order. A descriptor is a kind byte, then the
//! decoded and the encoded length, LE u64 (both zero for an empty body):
//!
//! | kind | encoded bytes |
//! |---|---|
//! | 0, empty | none |
//! | 1, zstd | one zstd frame with a content checksum |
//! | 2, pages | a [page run](super::pages) list, then one zstd frame of the stored units |
//!
//! Each backend codec still owns its bodies, their order and their meaning.
//! Encoding is a pure function of the bytes and the [`Frame`]: one thread and
//! fixed parameters, with zstd pinned by `Cargo.lock`, so equal snapshots
//! encode to equal bytes on every host.
use super::{
    pages::{Runs, LIST_BYTES, RUN_BYTES, UNIT},
    CodecError, Reader, Result, Writer,
};
use std::io::{self, Read, Write};

const EMPTY: u8 = 0;
const ZSTD: u8 = 1;
const PAGES: u8 = 2;
/// The largest window a frame may use, 128 MiB. The decoder is told to refuse
/// a frame that asks for more; zstd skips that check only when it decodes a
/// whole frame of declared size in one pass, straight into the output.
pub const WINDOW_LOG_MAX: u32 = 27;
/// What decoding one body allocates besides its output and its window, which
/// are charged on their own, rounded up: the zstd crate's input buffer
/// (128 KiB and 3 bytes), zstd's own input buffer (one block, at most
/// 128 KiB), the two blocks and 64 bytes its output buffer holds beyond the
/// window, and its context.
pub const DECODER_SCRATCH: u64 = 1 << 20;
/// A zstd frame's magic number, and the content checksum flag in the frame
/// header descriptor byte after it.
const ZSTD_MAGIC: [u8; 4] = 0xFD2F_B528u32.to_le_bytes();
const CONTENT_CHECKSUM: u8 = 1 << 2;

/// How a body's zstd frame is made. Changing one changes the bytes of every
/// new capture, so each is one fixed parameter set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    /// Level 1 with long-distance matching over the largest window, for bodies
    /// whose repeats lie far apart, such as boot inputs.
    Long,
    /// Level 1 with zstd's default window, for bodies that long matching only
    /// slows, such as disk sectors.
    Plain,
    /// A memory image in [run form](super::pages): the body is its run list
    /// and its stored units in one [`Frame::Long`] frame whose window is no
    /// larger than the image. Zero units cost nothing and a unit that repeats
    /// the one stored before it costs nothing more; long matching finds the
    /// copies that are not unit-aligned.
    Pages,
}

/// One body ready to write: its kind, decoded length and encoded bytes.
#[derive(Clone, Debug)]
pub struct Encoded {
    kind: u8,
    decoded: u64,
    bytes: Vec<u8>,
}
/// An encoder for a frame of at most `bytes` source bytes, whose buffer has
/// room for `prefix` more bytes that the caller puts in front of the frame
/// once it is finished. The worst case is reserved up front: an
/// incompressible body would otherwise double the buffer as it grows, holding
/// up to three times its size at once. Capacity never written costs no
/// memory, and a body lives only until it is written. A refused reservation
/// is an error, not an abort.
fn encoder(
    frame: Frame,
    window_log: u32,
    size: Option<u64>,
    bytes: usize,
    prefix: usize,
) -> io::Result<zstd::stream::write::Encoder<'static, Vec<u8>>> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(prefix + zstd::zstd_safe::compress_bound(bytes))
        .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "snapshot body frame"))?;
    let mut encoder = zstd::stream::write::Encoder::new(output, 1)?;
    encoder.include_checksum(true)?;
    encoder.set_pledged_src_size(size)?;
    if frame != Frame::Plain {
        encoder.long_distance_matching(true)?;
        encoder.window_log(window_log)?;
    }
    Ok(encoder)
}
/// A page body's window: the largest power of two no larger than the body,
/// up to 128 MiB. Its frame declares no content size, so zstd allocates the
/// whole window to decode it; this keeps that within the body's length.
fn page_window_log(decoded: u64) -> u32 {
    decoded.max(1).ilog2().min(WINDOW_LOG_MAX)
}
impl Encoded {
    /// Encode `bytes` as one body; empty bytes become an empty body.
    pub fn new(bytes: &[u8], frame: Frame) -> io::Result<Self> {
        if bytes.is_empty() {
            return Ok(Self {
                kind: EMPTY,
                decoded: 0,
                bytes: Vec::new(),
            });
        }
        if frame == Frame::Pages {
            return Self::pages(bytes);
        }
        let mut encoder = encoder(
            frame,
            WINDOW_LOG_MAX,
            Some(bytes.len() as u64),
            bytes.len(),
            0,
        )?;
        encoder.write_all(bytes)?;
        Ok(Self {
            kind: ZSTD,
            decoded: bytes.len() as u64,
            bytes: encoder.finish()?,
        })
    }
    /// `form` is an image in run form. The frame does not declare its size;
    /// the run list bounds it.
    fn pages(form: &[u8]) -> io::Result<Self> {
        let (runs, stored) = Runs::split(form).map_err(io::Error::other)?;
        // An image of no units is an empty body; a page body is never empty.
        if runs.units() == 0 {
            return Self::new(&[], Frame::Pages);
        }
        let list = &form[..form.len() - stored.len()];
        let decoded = runs.units() * UNIT as u64;
        let window = page_window_log(decoded);
        let mut frame = encoder(Frame::Pages, window, None, stored.len(), list.len())?;
        frame.get_mut().extend_from_slice(list);
        frame.write_all(stored)?;
        Ok(Self {
            kind: PAGES,
            decoded: runs.units() * UNIT as u64,
            bytes: frame.finish()?,
        })
    }
    /// Encode several bodies, each on its own thread. Every frame is still
    /// made on one thread, so the bytes do not depend on scheduling.
    pub fn all<const N: usize>(bodies: [(&[u8], Frame); N]) -> io::Result<[Self; N]> {
        std::thread::scope(|scope| {
            // A thread the host refuses is an error, not a panic; the threads
            // already started are joined all the same.
            let encoders = bodies.map(|(bytes, frame)| {
                std::thread::Builder::new().spawn_scoped(scope, move || Self::new(bytes, frame))
            });
            let mut failure = None;
            let encoded = encoders.map(|encoder| match encoder.map(|e| e.join()) {
                Ok(Ok(Ok(encoded))) => Some(encoded),
                Ok(Ok(Err(error))) | Err(error) => {
                    failure.get_or_insert(error);
                    None
                }
                Ok(Err(_)) => {
                    failure.get_or_insert(io::Error::other("snapshot body encoder panicked"));
                    None
                }
            });
            match failure {
                Some(error) => Err(error),
                None => Ok(encoded.map(|e| e.expect("every encoder succeeded"))),
            }
        })
    }
    /// The bytes [`Encoded::write`] writes.
    pub fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
    pub fn is_empty(&self) -> bool {
        self.kind == EMPTY
    }
    pub fn describe<W: Write>(&self, w: &mut Writer<'_, W>) -> Result<()> {
        w.u8(self.kind)?;
        w.u64(self.decoded)?;
        w.u64(self.len())
    }
    pub fn write<W: Write>(&self, w: &mut Writer<'_, W>) -> Result<()> {
        w.raw(&self.bytes)
    }
}

/// A body as its descriptor declares it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    kind: u8,
    decoded: usize,
    encoded: u64,
}
impl Descriptor {
    pub fn decoded(&self) -> usize {
        self.decoded
    }
}

impl<R: Read> Reader<'_, R> {
    /// Read `N` descriptors. Each decoded length is bounded by the blob quota
    /// and charged, with its decoder's window and scratch, before anything is allocated;
    /// the encoded bodies must fill the rest of the snapshot exactly.
    pub fn descriptors<const N: usize>(&mut self) -> Result<[Descriptor; N]> {
        let mut descriptors = [Descriptor {
            kind: EMPTY,
            decoded: 0,
            encoded: 0,
        }; N];
        let mut encoded = 0u64;
        for descriptor in &mut descriptors {
            *descriptor = self.descriptor()?;
            encoded = encoded
                .checked_add(descriptor.encoded)
                .ok_or(CodecError::Invalid("body framing"))?;
        }
        if encoded != self.remaining {
            return Err(CodecError::Invalid("body framing"));
        }
        Ok(descriptors)
    }
    fn descriptor(&mut self) -> Result<Descriptor> {
        let kind = self.u8()?;
        if kind > PAGES {
            return Err(CodecError::Invalid("body kind"));
        }
        let decoded = self.u64()?;
        if (kind == EMPTY) != (decoded == 0) {
            return Err(CodecError::Invalid("empty body length"));
        }
        if kind == PAGES && !decoded.is_multiple_of(UNIT as u64) {
            return Err(CodecError::Invalid("page body length"));
        }
        if decoded > self.limits.blob_bytes {
            return Err(CodecError::Limit("blob bytes"));
        }
        // The decoded body, the decoder's window, which is no larger, and the
        // decoder's other buffers. A zstd body's frame declares its content
        // size, so zstd's window buffer is never larger than the body. A page
        // body's frame does not, so zstd allocates its whole window; the
        // decoder refuses one wider than the body (`page_window_log`). A
        // crafted zstd frame without a size can still make zstd allocate up
        // to 128 MiB, one body at a time.
        self.charge(decoded)?;
        if kind != EMPTY {
            self.charge(decoded.min(1 << WINDOW_LOG_MAX))?;
            self.charge(DECODER_SCRATCH)?;
        }
        let encoded = self.u64()?;
        if (kind == EMPTY) != (encoded == 0) {
            return Err(CodecError::Invalid("empty body length"));
        }
        if encoded > self.remaining {
            return Err(CodecError::Invalid("body exceeds snapshot"));
        }
        // A nonempty page body's run list has its count, its digest and at
        // least one run.
        if kind == PAGES && encoded < LIST_BYTES + RUN_BYTES {
            return Err(CodecError::Invalid("page run count"));
        }
        Ok(Descriptor {
            kind,
            decoded: usize::try_from(decoded).map_err(|_| CodecError::Limit("host blob length"))?,
            encoded,
        })
    }
    /// Decode one body into `out`, which must be its decoded length and all
    /// zero: the file chooses the body's kind, and a page body leaves its zero
    /// units unwritten. The frame must yield exactly the bytes declared and
    /// end exactly where the body does; a run list must cover the body before
    /// any of it is written.
    pub fn body(&mut self, descriptor: &Descriptor, out: &mut [u8]) -> Result<()> {
        if out.len() != descriptor.decoded {
            return Err(CodecError::Invalid("body length"));
        }
        if descriptor.kind == EMPTY {
            return Ok(());
        }
        self.decode(descriptor, |source| match descriptor.kind {
            // No codec reads a body it wrote as page runs here: PV RAM goes
            // through `page_body`. The reader still decodes any kind a file
            // declares for any body, as the format allows, so a page body
            // expands to the image it describes instead of being refused.
            PAGES => {
                let runs = runs(source, descriptor)?;
                Ok(Box::new(move |mut stored: &mut dyn Read| {
                    runs.expand(&mut stored, out)
                }))
            }
            _ => Ok(Box::new(|stored: &mut dyn Read| {
                stored.read_exact(out).map_err(CodecError::Io)
            })),
        })
    }
    /// Decode a page-run body in run form. `place` gets its validated runs
    /// and returns where the run form goes: exactly the run list's length
    /// plus the stored units'. An empty body is an image of no units, whose
    /// run form is a zero run count.
    pub fn page_body<'o>(
        &mut self,
        descriptor: &Descriptor,
        place: impl FnOnce(&Runs) -> Result<&'o mut [u8]>,
    ) -> Result<()> {
        // The run form keeps the run list as well as the stored units, so it
        // can be longer than the decoded length already charged; the excess
        // is charged before `place` allocates.
        let excess = |runs: &Runs| form_len(runs).saturating_sub(descriptor.decoded as u64);
        let fit = |runs: &Runs| {
            let out = place(runs)?;
            if out.len() as u64 != form_len(runs) {
                return Err(CodecError::Invalid("page run form length"));
            }
            Ok(out)
        };
        match descriptor.kind {
            EMPTY => {
                let runs = Runs::default();
                self.charge(excess(&runs))?;
                return Ok(runs.write(&mut fit(&runs)?)?);
            }
            PAGES => {}
            _ => return Err(CodecError::Invalid("body is not page runs")),
        }
        self.decode(descriptor, |source| {
            let runs = runs(source, descriptor)?;
            source.reader.charge(excess(&runs))?;
            let list = runs.encoded_len() as usize;
            let out = fit(&runs)?;
            runs.write(&mut &mut out[..list])?;
            Ok(Box::new(move |stored: &mut dyn Read| {
                stored.read_exact(&mut out[list..]).map_err(CodecError::Io)
            }))
        })
    }
    /// Decode one nonempty body: `start` reads what precedes its frame and
    /// returns what fills from the frame.
    fn decode<'o>(
        &mut self,
        descriptor: &Descriptor,
        start: impl FnOnce(&mut Source<'_, '_, R>) -> Result<Fill<'o>>,
    ) -> Result<()> {
        if descriptor.encoded > self.remaining {
            return Err(CodecError::Invalid("truncated body"));
        }
        let mut source = Source {
            reader: self,
            left: descriptor.encoded,
            error: None,
        };
        let window = match descriptor.kind {
            PAGES => page_window_log(descriptor.decoded as u64),
            _ => WINDOW_LOG_MAX,
        };
        let declared = (descriptor.kind != PAGES).then_some(descriptor.decoded as u64);
        let result =
            start(&mut source).and_then(|fill| inflate(&mut source, window, declared, fill));
        if let Some(error) = source.error.take() {
            return Err(error.into());
        }
        result
    }
}
/// The length of an image's run form: its run list and stored units.
fn form_len(runs: &Runs) -> u64 {
    runs.encoded_len() + runs.stored() * UNIT as u64
}
/// A page body's run list. Its validated count is charged, each run as an
/// item and its storage, before the list is reserved.
fn runs<R: Read>(source: &mut Source<'_, '_, R>, descriptor: &Descriptor) -> Result<Runs> {
    let units = (descriptor.decoded / UNIT) as u64;
    let count = Runs::count(source, descriptor.encoded, units)?;
    source.reader.claim_items(count)?;
    source
        .reader
        .charge(count * std::mem::size_of::<(u8, u32)>() as u64)?;
    Runs::read(source, count, units)
}
/// Fills a body from its frame's decoded bytes.
type Fill<'o> = Box<dyn FnOnce(&mut dyn Read) -> Result<()> + 'o>;
/// `declared` is the length a whole-body frame must declare; a page frame
/// declares none.
fn inflate<R: Read>(
    source: &mut Source<'_, '_, R>,
    window_log: u32,
    declared: Option<u64>,
    fill: Fill<'_>,
) -> Result<()> {
    // The format requires the frame's content checksum; zstd would decode a
    // frame without one.
    let mut header = [0u8; 18];
    source
        .read_exact(&mut header[..5])
        .map_err(|_| CodecError::Invalid("compressed body"))?;
    if header[..4] != ZSTD_MAGIC || header[4] & CONTENT_CHECKSUM == 0 {
        return Err(CodecError::Invalid("compressed body without a checksum"));
    }
    // A whole-body frame must declare the body's length, as every writer
    // does: zstd then sizes its window by that length, which the allocation
    // charge covers, and not by the header's window, up to 128 MiB. A page
    // frame streams its stored units, so it declares no length; its window
    // is bounded by the body's instead (page_window_log).
    let descriptor = header[4];
    let single_segment = descriptor & 0x20 != 0;
    let content_size = match descriptor >> 6 {
        0 if single_segment => 1,
        0 => 0,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let dictionary = [0, 1, 2, 4][usize::from(descriptor & 3)];
    let length = 5 + usize::from(!single_segment) + dictionary + content_size;
    source
        .read_exact(&mut header[5..length])
        .map_err(|_| CodecError::Invalid("compressed body"))?;
    if declared.is_some()
        && (content_size == 0
            || zstd::zstd_safe::get_frame_content_size(&header[..length]).ok() != Some(declared))
    {
        return Err(CodecError::Invalid("compressed body without its length"));
    }
    let input = (&header[..length]).chain(&mut *source);
    let mut decoder = zstd::stream::read::Decoder::new(input)?.single_frame();
    decoder.window_log_max(window_log)?;
    fill(&mut decoder).map_err(|error| match error {
        CodecError::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            CodecError::Invalid("compressed body shorter than declared")
        }
        CodecError::Io(_) => CodecError::Invalid("compressed body"),
        other => other,
    })?;
    // The frame's last bytes (its checksum) may not be read yet, so this can
    // read the underlying reader, which may be interrupted like any other read.
    let mut byte = [0u8];
    let more = loop {
        match decoder.read(&mut byte) {
            Ok(read) => break read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(CodecError::Invalid("compressed body")),
        }
    };
    if more != 0 {
        return Err(CodecError::Invalid("compressed body longer than declared"));
    }
    let rest = decoder.finish();
    if !rest.buffer().is_empty() || rest.get_ref().get_ref().1.left != 0 {
        return Err(CodecError::Invalid("bytes after compressed body"));
    }
    Ok(())
}
/// The encoded bytes of one body. An error from the underlying reader is kept
/// so that it is reported as I/O rather than as a bad frame.
struct Source<'s, 'a, R> {
    reader: &'s mut Reader<'a, R>,
    left: u64,
    error: Option<io::Error>,
}
impl<R: Read> Read for Source<'_, '_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = usize::try_from(self.left).map_or(bytes.len(), |left| left.min(bytes.len()));
        if count == 0 {
            return Ok(0);
        }
        match self.reader.input.read(&mut bytes[..count]) {
            Ok(read) => {
                self.left -= read as u64;
                self.reader.remaining -= read as u64;
                Ok(read)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
            Err(error) => {
                let kind = error.kind();
                self.error = Some(error);
                Err(io::Error::from(kind))
            }
        }
    }
}

#[cfg(test)]
mod tests;
