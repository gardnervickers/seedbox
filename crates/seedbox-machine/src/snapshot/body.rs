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
//!
//! Each backend codec still owns its bodies, their order and their meaning.
//! Encoding is a pure function of the bytes and the [`Frame`]: one thread and
//! fixed parameters, with zstd pinned by `Cargo.lock`, so equal snapshots
//! encode to equal bytes on every host.
use super::{CodecError, Reader, Result, Writer};
use std::io::{self, Read, Write};

const EMPTY: u8 = 0;
const ZSTD: u8 = 1;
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
    /// slows, such as disk sectors and RAM.
    Plain,
}

/// One body ready to write: its decoded length and its frame, if any.
#[derive(Debug)]
pub struct Encoded {
    decoded: u64,
    frame: Option<Vec<u8>>,
}
impl Encoded {
    /// Encode `bytes` as one frame; empty bytes become an empty body.
    pub fn new(bytes: &[u8], frame: Frame) -> io::Result<Self> {
        if bytes.is_empty() {
            return Ok(Self {
                decoded: 0,
                frame: None,
            });
        }
        // Room for the worst case up front: an incompressible body would
        // otherwise double the frame's buffer as it grows, holding up to three
        // times its size at once. Capacity never written costs no memory, and
        // the frame lives only until it is written. A refused reservation is
        // an error, not an abort.
        let mut output = Vec::new();
        output
            .try_reserve_exact(zstd::zstd_safe::compress_bound(bytes.len()))
            .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "snapshot body frame"))?;
        let mut encoder = zstd::stream::write::Encoder::new(output, 1)?;
        encoder.include_checksum(true)?;
        encoder.set_pledged_src_size(Some(bytes.len() as u64))?;
        if frame == Frame::Long {
            encoder.long_distance_matching(true)?;
            encoder.window_log(WINDOW_LOG_MAX)?;
        }
        encoder.write_all(bytes)?;
        Ok(Self {
            decoded: bytes.len() as u64,
            frame: Some(encoder.finish()?),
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
        self.frame.as_ref().map_or(0, |f| f.len() as u64)
    }
    pub fn is_empty(&self) -> bool {
        self.frame.is_none()
    }
    pub fn describe<W: Write>(&self, w: &mut Writer<'_, W>) -> Result<()> {
        w.u8(if self.frame.is_some() { ZSTD } else { EMPTY })?;
        w.u64(self.decoded)?;
        w.u64(self.len())
    }
    pub fn write<W: Write>(&self, w: &mut Writer<'_, W>) -> Result<()> {
        match &self.frame {
            None => Ok(()),
            Some(frame) => w.raw(frame),
        }
    }
}

/// A body as its descriptor declares it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    zstd: bool,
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
    /// and charged, with its decoder's window, before anything is allocated;
    /// the encoded bodies must fill the rest of the snapshot exactly.
    pub fn descriptors<const N: usize>(&mut self) -> Result<[Descriptor; N]> {
        let mut descriptors = [Descriptor {
            zstd: false,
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
        let zstd = match self.u8()? {
            EMPTY => false,
            ZSTD => true,
            _ => return Err(CodecError::Invalid("body kind")),
        };
        let decoded = self.u64()?;
        if zstd != (decoded != 0) {
            return Err(CodecError::Invalid("empty body length"));
        }
        if decoded > self.limits.blob_bytes {
            return Err(CodecError::Limit("blob bytes"));
        }
        // The decoded body, the decoder's window and its other buffers. The
        // frames written here declare their content size, so zstd's window
        // buffer is never larger than the body. A frame without one (only a
        // crafted file has it) makes zstd allocate its header's window, up to
        // 128 MiB, however small the body; bodies decode one at a time, so
        // that is one window at most.
        self.charge(decoded)?;
        if zstd {
            self.charge(decoded.min(1 << WINDOW_LOG_MAX))?;
            self.charge(DECODER_SCRATCH)?;
        }
        let encoded = self.u64()?;
        if zstd != (encoded != 0) {
            return Err(CodecError::Invalid("empty body length"));
        }
        if encoded > self.remaining {
            return Err(CodecError::Invalid("body exceeds snapshot"));
        }
        Ok(Descriptor {
            zstd,
            decoded: usize::try_from(decoded).map_err(|_| CodecError::Limit("host blob length"))?,
            encoded,
        })
    }
    /// Decode one body into `out`, which must be its decoded length. The frame
    /// must yield exactly that many bytes and end exactly where the body does.
    pub fn body(&mut self, descriptor: &Descriptor, out: &mut [u8]) -> Result<()> {
        if out.len() != descriptor.decoded {
            return Err(CodecError::Invalid("body length"));
        }
        if !descriptor.zstd {
            return Ok(());
        }
        if descriptor.encoded > self.remaining {
            return Err(CodecError::Invalid("truncated body"));
        }
        let mut source = Source {
            reader: self,
            left: descriptor.encoded,
            error: None,
        };
        let result = inflate(&mut source, out, descriptor.decoded as u64);
        if let Some(error) = source.error.take() {
            return Err(error.into());
        }
        result
    }
}
fn inflate<R: Read>(source: &mut Source<'_, '_, R>, out: &mut [u8], decoded: u64) -> Result<()> {
    // The format requires the frame's content checksum; zstd would decode a
    // frame without one.
    let mut header = [0u8; 18];
    source
        .read_exact(&mut header[..5])
        .map_err(|_| CodecError::Invalid("compressed body"))?;
    if header[..4] != ZSTD_MAGIC || header[4] & CONTENT_CHECKSUM == 0 {
        return Err(CodecError::Invalid("compressed body without a checksum"));
    }
    // The frame must declare the body's length, as every writer does: zstd
    // then sizes its window by that length, which the allocation charge
    // covers, and not by the header's window, up to 128 MiB.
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
    if content_size == 0
        || !matches!(
            zstd::zstd_safe::get_frame_content_size(&header[..length]),
            Ok(Some(size)) if size == decoded
        )
    {
        return Err(CodecError::Invalid("compressed body without its length"));
    }
    let input = (&header[..length]).chain(&mut *source);
    let mut decoder = zstd::stream::read::Decoder::new(input)?.single_frame();
    decoder.window_log_max(WINDOW_LOG_MAX)?;
    decoder
        .read_exact(out)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => {
                CodecError::Invalid("compressed body shorter than declared")
            }
            _ => CodecError::Invalid("compressed body"),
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
